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

/// Between one frame and asking for the next, so a slow OBS is asked less often.
const GAP: Duration = Duration::from_millis(33);
/// Without a good frame for this long, the last one is stale.
const STALE: Duration = Duration::from_secs(1);

#[derive(Clone, Default, PartialEq)]
pub struct Frame {
    pub jpeg: Option<Arc<[u8]>>,
    /// The frame has stopped updating, and must look it.
    pub stale: bool,
    /// Counts the clears: the channel keeps only the newest frame, so a reader
    /// can miss the clear itself.
    pub cut: u64,
}

/// The scene there is to picture, and whether anyone is looking.
fn look(
    snapshots: &mut watch::Receiver<Snapshot>,
    visible: &mut watch::Receiver<bool>,
) -> (Option<SceneName>, bool) {
    let snapshot = snapshots.borrow_and_update();
    let usable = snapshot.connection.is_usable();
    let scene = snapshot.scene.clone().filter(|_| usable);
    (scene, *visible.borrow_and_update())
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
    let (mut scene, mut shown) = look(&mut snapshots, &mut visible);
    let mut last = None;
    let mut good = Instant::now();
    let mut cut = 0;
    loop {
        let pictured = scene.clone().filter(|_| shown);
        let shot = async {
            match &pictured {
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
                    if jpeg.is_some() {
                        last = jpeg;
                        good = Instant::now();
                    }
                    let jpeg = last.clone();
                    let stale = good.elapsed() >= STALE;
                    publish(&frames, Frame { jpeg, stale, cut });
                    next = Some(Instant::now() + GAP);
                }
                () = sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => break,
            }
            let now = look(&mut snapshots, &mut visible);
            if now == (scene.clone(), shown) {
                continue;
            }
            let same = now.0 == scene;
            (scene, shown) = now;
            good = Instant::now();
            // Hiding keeps the picture, or the preview would open on an empty
            // box and blink when the first new frame came.
            if !same {
                last = None;
                cut += 1;
                publish(
                    &frames,
                    Frame {
                        cut,
                        ..Frame::default()
                    },
                );
            }
            break;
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
    async fn the_picture_keeps_up_and_a_slow_obs_is_asked_less_often() {
        let rig = Rig::new();
        run(&rig, async |hud| {
            wait(10).await;
            assert_eq!(hud.picture().as_deref(), Some(BROWSER));
            let taken = shots(&rig);
            wait(1000).await;
            assert!((25..=31).contains(&(shots(&rig) - taken)));

            // Not about the picture, so not a reason to look.
            let taken = shots(&rig);
            for zoom in 1..=20 {
                hud.show(|s| s.zoom = f64::from(zoom));
                wait(1).await;
            }
            assert!(shots(&rig) - taken <= 1);

            rig.state().shot_delay = Duration::from_millis(300);
            wait(1000).await;
            let taken = shots(&rig);
            wait(1000).await;
            assert!((2..=4).contains(&(shots(&rig) - taken)));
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
            let taken = shots(&rig);
            wait(5000).await;
            assert_eq!(shots(&rig), taken, "hidden");
            assert_eq!(hud.picture().as_deref(), Some(BROWSER), "to open with");

            hud.visible.send_replace(true);
            wait(1).await;
            assert_eq!(shots(&rig), taken + 1, "at once when shown again");
            assert!(!hud.stale());

            hud.visible.send_replace(false);
            wait(10).await;
            hud.show(|s| s.scene = Some(SceneName(TERMINAL.into())));
            wait(10).await;
            assert!(hud.picture().is_none(), "not a scene left while hidden");
            hud.visible.send_replace(true);
            wait(10).await;
            assert_eq!(hud.picture().as_deref(), Some(TERMINAL));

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
            wait(100).await;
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
            assert!(!hud.stale(), "a hiccup");
            wait(600).await;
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
