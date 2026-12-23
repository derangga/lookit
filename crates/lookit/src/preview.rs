//! OBS's program scene, as frames for the HUD's preview. It runs beside the
//! session and only reads, so its failures never reach the zoom.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use lookit_core::SceneName;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use crate::obs::{ScreenshotRequest, ScreenshotResponse};
use crate::resolve::Requests;
use crate::session::Snapshot;

const REST: Duration = Duration::from_millis(500);
/// An ease is over in well under `BURST`, so a press shows as it happens.
const FAST: Duration = Duration::from_millis(125);
const BURST: Duration = Duration::from_secs(1);

#[derive(Clone, Default, PartialEq)]
pub struct Frame {
    pub jpeg: Option<Arc<[u8]>>,
    /// The frame has stopped updating, and must look it.
    pub stale: bool,
    /// Counts the clears: the channel keeps only the newest frame, so a reader
    /// can miss the clear itself.
    pub cut: u64,
}

/// What of the outside world the feed acts on.
#[derive(PartialEq)]
struct Seen {
    /// The scene to picture, if one should be.
    scene: Option<SceneName>,
    zoom: f64,
    visible: bool,
}

fn look(snapshots: &mut watch::Receiver<Snapshot>, visible: &mut watch::Receiver<bool>) -> Seen {
    let visible = *visible.borrow_and_update();
    let snapshot = snapshots.borrow_and_update();
    Seen {
        scene: snapshot
            .scene
            .clone()
            .filter(|_| visible && snapshot.connection.is_usable()),
        zoom: snapshot.zoom,
        visible,
    }
}

fn publish(frames: &watch::Sender<Frame>, next: Frame) {
    frames.send_if_modified(|last| {
        let changed = *last != next;
        if changed {
            *last = next;
        }
        changed
    });
}

/// Runs until the session drops its `Snapshot` sender.
pub async fn feed(
    obs: Arc<impl Requests>,
    mut snapshots: watch::Receiver<Snapshot>,
    mut visible: watch::Receiver<bool>,
    frames: watch::Sender<Frame>,
) {
    let mut seen = look(&mut snapshots, &mut visible);
    let mut burst = Instant::now();
    let mut last = None;
    let mut failures = 0;
    let mut cut = 0;
    loop {
        let scene = seen.scene.clone();
        let shot = async {
            match &scene {
                Some(scene) => screenshot(&*obs, scene).await,
                // Nothing to picture: only a change ends this.
                None => std::future::pending().await,
            }
        };
        tokio::pin!(shot);
        // Set once the shot is in: when to take the next.
        let mut next: Option<Instant> = None;
        loop {
            tokio::select! {
                // Changes first, so a shot of a scene just left is never shown.
                biased;
                changed = snapshots.changed() => if changed.is_err() {
                    return;
                },
                Ok(()) = visible.changed() => {}
                jpeg = &mut shot, if next.is_none() => {
                    match jpeg {
                        Some(jpeg) => {
                            last = Some(jpeg);
                            failures = 0;
                        }
                        None => failures += 1,
                    }
                    let jpeg = last.clone();
                    let stale = failures >= 2;
                    publish(&frames, Frame { jpeg, stale, cut });
                    let fast = Instant::now() < burst;
                    next = Some(Instant::now() + if fast { FAST } else { REST });
                }
                () = sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => break,
            }
            let now = look(&mut snapshots, &mut visible);
            let woken = now.zoom != seen.zoom || (now.visible && !seen.visible);
            let moved = now.scene != seen.scene;
            seen = now;
            if woken {
                burst = Instant::now() + BURST;
            }
            if moved {
                last = None;
                failures = 0;
                cut += 1;
                publish(
                    &frames,
                    Frame {
                        cut,
                        ..Frame::default()
                    },
                );
                break;
            }
            if woken && next.is_some() {
                break;
            }
        }
    }
}

/// `None` is a failure: keep what was there.
async fn screenshot(obs: &impl Requests, scene: &SceneName) -> Option<Arc<[u8]>> {
    let response: ScreenshotResponse = obs
        .call("GetSourceScreenshot", ScreenshotRequest::new(scene))
        .await
        .ok()?;
    jpeg_bytes(&response.image_data)
        .filter(|bytes| !bytes.is_empty())
        .map(Into::into)
}

/// The bytes inside a `data:image/jpg;base64,` URI. Untrusted input from the
/// socket: decoding something is not the same as having been given an image.
fn jpeg_bytes(uri: &str) -> Option<Vec<u8>> {
    let (_, payload) = uri.strip_prefix("data:")?.split_once(',')?;
    STANDARD.decode(payload).ok()
}

#[cfg(test)]
mod tests {
    use tokio::time::sleep;

    use super::*;
    use crate::obs::{Connection, DisconnectReason, ObsError};
    use crate::resolve::tests::{BROWSER, Rig, TERMINAL};

    #[test]
    fn only_a_data_uri_is_decoded() {
        let payload = STANDARD.encode("lookit");
        let uri = format!("data:image/jpg;base64,{payload}");
        assert_eq!(jpeg_bytes(&uri), Some(b"lookit".to_vec()));
        assert_eq!(jpeg_bytes("data:image/png;base64,"), Some(Vec::new()));
        for refused in [
            payload.as_str(),
            "data:image/jpg;base64",
            "",
            "data:image/jpg;base64,not valid base64!",
        ] {
            assert_eq!(jpeg_bytes(refused), None, "{refused}");
        }
    }

    struct Hud {
        snapshots: watch::Sender<Snapshot>,
        visible: watch::Sender<bool>,
        frames: watch::Receiver<Frame>,
    }

    impl Hud {
        fn show(&self, edit: impl FnOnce(&mut Snapshot)) {
            self.snapshots.send_modify(edit);
        }

        /// The picture as text, which the Rig makes the scene's name.
        fn picture(&self) -> Option<String> {
            let jpeg = self.frames.borrow().jpeg.clone()?;
            Some(String::from_utf8(jpeg.to_vec()).unwrap())
        }

        fn stale(&self) -> bool {
            self.frames.borrow().stale
        }
    }

    async fn wait(ms: u64) {
        sleep(Duration::from_millis(ms)).await;
    }

    fn shots(rig: &Rig) -> usize {
        let log = &rig.state().log;
        log.iter().filter(|e| e.0 == "GetSourceScreenshot").count()
    }

    fn ready() -> Snapshot {
        Snapshot {
            connection: Connection::Identified,
            scene: Some(SceneName(BROWSER.into())),
            ..Snapshot::default()
        }
    }

    async fn run<F: Future<Output = ()>>(rig: &Arc<Rig>, test: impl FnOnce(Hud) -> F) {
        let (snapshots, snapshot_rx) = watch::channel(ready());
        let (visible, visible_rx) = watch::channel(true);
        let (frame_tx, frames) = watch::channel(Frame::default());
        let hud = Hud {
            snapshots,
            visible,
            frames,
        };
        // `test` drops the sender, which is what ends the feed.
        tokio::join!(
            feed(rig.clone(), snapshot_rx, visible_rx, frame_tx),
            test(hud)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn two_frames_a_second_and_eight_just_after_a_change() {
        let rig = Rig::new();
        run(&rig, async |hud| {
            wait(10).await;
            assert_eq!(hud.picture().as_deref(), Some(BROWSER));
            wait(2000).await;
            assert_eq!(shots(&rig), 5);
            // Not about the picture, so not a reason to look.
            hud.show(|s| s.discardable = true);
            wait(1).await;
            assert_eq!(shots(&rig), 5);

            hud.show(|s| s.zoom = 2.0);
            wait(1).await;
            assert_eq!(shots(&rig), 6, "at once");
            wait(1000).await;
            assert_eq!(shots(&rig), 14);
            wait(2000).await;
            assert_eq!(shots(&rig), 18);
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_taken_while_there_is_nothing_to_show() {
        let rig = Rig::new();
        run(&rig, async |hud| {
            wait(10).await;
            hud.visible.send_replace(false);
            wait(10).await;
            assert!(hud.picture().is_none());
            let taken = shots(&rig);
            wait(5000).await;
            assert_eq!(shots(&rig), taken, "hidden");

            hud.visible.send_replace(true);
            wait(1010).await;
            assert_eq!(shots(&rig), taken + 9, "fast when shown again");

            let lost = Connection::Disconnected(DisconnectReason::Refused);
            hud.show(|s| s.connection = lost);
            wait(10).await;
            assert!(hud.picture().is_none());
            let taken = shots(&rig);
            wait(5000).await;
            hud.show(|s| {
                s.connection = Connection::Identified;
                s.scene = None;
            });
            wait(5000).await;
            assert_eq!(shots(&rig), taken, "no scene");
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_frame_of_the_scene_just_left_is_never_shown() {
        let rig = Rig::new();
        run(&rig, async |hud| {
            wait(10).await;
            rig.state().shot_delay = Duration::from_millis(300);
            // Into a shot of the browser, still on its way.
            wait(600).await;
            hud.show(|s| s.scene = Some(SceneName(TERMINAL.into())));
            wait(1).await;
            assert!(hud.picture().is_none(), "the old one is taken down");
            wait(250).await;
            assert!(hud.picture().is_none(), "the late one is not shown");
            wait(100).await;
            assert_eq!(hud.picture().as_deref(), Some(TERMINAL));
            assert_eq!(hud.frames.borrow().cut, 1, "a reader that missed the clear");
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_of_failures_marks_the_last_frame_stale() {
        let rig = Rig::new();
        run(&rig, async |hud| {
            wait(10).await;
            rig.state().fail = Some(ObsError::TimedOut);
            wait(500).await;
            assert!(!hud.stale(), "one hiccup");
            wait(500).await;
            assert!(hud.stale());
            assert_eq!(hud.picture().as_deref(), Some(BROWSER));

            rig.state().fail = None;
            wait(500).await;
            assert!(!hud.stale());

            for bad in ["not a data uri", "data:image/jpg;base64,"] {
                rig.state().shot = Some(bad.into());
                wait(1100).await;
                assert!(hud.stale(), "{bad}");
                assert_eq!(hud.picture().as_deref(), Some(BROWSER));
            }
        })
        .await;
    }
}
