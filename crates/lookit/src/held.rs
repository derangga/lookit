//! Invariants 1 and 2 as types: the only way to send a frame is to hold a dirty
//! scene item, and holding one has journalled its Pristine transform first.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use lookit_core::{SceneItemId, SceneName};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::journal::{Journal, JournalError, Pristine};
use crate::obs::{DisconnectReason, ObsClient, ObsError, SetSceneItemTransform, Transform};

type Frame = SetSceneItemTransform;

/// The one write ever made to OBS.
pub trait Obs: Send + Sync + 'static {
    fn set_transform(&self, frame: Frame) -> impl Future<Output = Result<(), ObsError>> + Send;
}

impl Obs for ObsClient {
    async fn set_transform(&self, frame: Frame) -> Result<(), ObsError> {
        // OBS keeps a cropped item's picture for a whole frame but resizes it on
        // every draw. A crop landing in between shows the old picture at the new
        // size: a jump when zooming in, black when zooming out.
        self.send_on_frame("SetSceneItemTransform", frame).await
    }
}

/// `watch` holds one value and the newest wins, which is the coalescing rule.
pub struct FrameSender {
    /// The journalled item, the only one a frame can reach.
    scene: SceneName,
    item: SceneItemId,
    tx: watch::Sender<Option<Frame>>,
    failed: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl FrameSender {
    /// `after` is an earlier sender still draining. Nothing is sent until it is
    /// done, so finishing this one finishes that one too.
    fn spawn(obs: Arc<impl Obs>, pristine: &Pristine, after: Option<JoinHandle<()>>) -> Self {
        let (tx, mut rx) = watch::channel(None);
        let failed = Arc::new(AtomicBool::new(false));
        let flag = failed.clone();
        let task = tokio::spawn(async move {
            if let Some(earlier) = after {
                let _ = earlier.await;
            }
            while rx.changed().await.is_ok() {
                let next: Option<Frame> = rx.borrow_and_update().clone();
                if let Some(frame) = next {
                    flag.store(obs.set_transform(frame).await.is_err(), Ordering::Relaxed);
                }
            }
        });
        Self {
            scene: pristine.scene.clone(),
            item: pristine.item_id,
            tx,
            failed,
            task,
        }
    }

    /// Never waits on OBS. Drops a frame OBS already has, unless that frame failed.
    pub fn post(&self, transform: Transform) {
        let frame = Frame::new(&self.scene, self.item, transform);
        let resend = self.failed.swap(false, Ordering::Relaxed);
        self.tx.send_if_modified(|last| {
            let send = resend || last.as_ref() != Some(&frame);
            if send {
                *last = Some(frame);
            }
            send
        });
    }

    /// Takes no more frames. The task ends once nothing of ours is on the wire
    /// or waiting to be.
    fn finish(self) -> JoinHandle<()> {
        self.task
    }
}

struct Held {
    pristine: Pristine,
    frames: FrameSender,
}

impl Held {
    fn acquire(
        pristine: Pristine,
        journal: &Journal,
        obs: Arc<impl Obs>,
        after: &mut Option<JoinHandle<()>>,
    ) -> Result<Self, JournalError> {
        journal.write(&pristine)?;
        let frames = FrameSender::spawn(obs, &pristine, after.take());
        Ok(Self { pristine, frames })
    }

    /// Consumes the sender, so no frame can be posted from here on.
    fn release(self) -> (Pristine, JoinHandle<()>) {
        (self.pristine, self.frames.finish())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreError {
    /// OBS would not apply it. The journal stays.
    Obs(ObsError),
    /// Unreadable, or the layout is back but the file could not be removed.
    Journal(JournalError),
}

impl RestoreError {
    pub fn message(&self) -> String {
        match self {
            Self::Obs(error) => format!(
                "Could not restore your layout — {}",
                DisconnectReason::from(error.clone()).message()
            ),
            Self::Journal(JournalError::Corrupt(detail)) => {
                format!("Cannot read the saved layout — {detail}")
            }
            Self::Journal(JournalError::DeleteFailed(detail)) => {
                format!("Layout restored, but the journal remains — {detail}")
            }
            Self::Journal(error) => error.message(),
        }
    }
}

/// Put the user's framing back, then forget it. The delete must stay after OBS
/// confirms.
async fn restore(
    pristine: &Pristine,
    journal: &Journal,
    obs: &impl Obs,
) -> Result<(), RestoreError> {
    let frame = Frame::new(
        &pristine.scene,
        pristine.item_id,
        pristine.transform.clone(),
    );
    obs.set_transform(frame).await.map_err(RestoreError::Obs)?;
    journal.delete().map_err(RestoreError::Journal)
}

enum State {
    Clean,
    Held(Held),
    /// Released, but OBS has not confirmed the restore or the journal remains.
    AwaitingRestore(Pristine),
}

/// At most one dirty scene item (invariant 2).
pub struct DirtyScope<O: Obs> {
    journal: Journal,
    obs: Arc<O>,
    state: State,
    /// The released sender's task, kept here until it ends so that a release
    /// dropped halfway cannot lose track of its frames.
    draining: Option<JoinHandle<()>>,
}

impl<O: Obs> DirtyScope<O> {
    pub fn new(journal: Journal, obs: Arc<O>) -> Self {
        Self {
            journal,
            obs,
            state: State::Clean,
            draining: None,
        }
    }

    /// The first pristine while dirty, `None` when clean.
    pub fn pristine(&self) -> Option<&Pristine> {
        match &self.state {
            State::Clean => None,
            State::Held(held) => Some(&held.pristine),
            State::AwaitingRestore(pristine) => Some(pristine),
        }
    }

    pub fn frames(&self) -> Option<&FrameSender> {
        match &self.state {
            State::Held(held) => Some(&held.frames),
            _ => None,
        }
    }

    /// A journal left behind is still owed, and writing over it would lose the
    /// only record of that layout.
    fn adopt_leftover(&mut self) -> Result<(), JournalError> {
        if let State::Clean = self.state
            && let Some(left) = self.journal.read()?
        {
            self.state = State::AwaitingRestore(left);
        }
        Ok(())
    }

    /// Acquiring the item already held keeps the first pristine: the one passed
    /// in may be cropped by us. On success [`Self::frames`] is `Some`.
    pub fn acquire(&mut self, pristine: Pristine) -> Result<(), JournalError> {
        self.adopt_leftover()?;
        let first = match self.pristine() {
            Some(held) if held.scene != pristine.scene || held.item_id != pristine.item_id => {
                return Err(JournalError::StillHeld(held.input_name.clone()));
            }
            Some(held) => held.clone(),
            None => pristine,
        };
        if !matches!(self.state, State::Held(_)) {
            let held = Held::acquire(first, &self.journal, self.obs.clone(), &mut self.draining)?;
            self.state = State::Held(held);
        }
        Ok(())
    }

    /// For launch: a journal on disk means the previous run died dirty. Call
    /// again to retry after a failure.
    pub async fn restore_leftover(&mut self) -> Result<(), RestoreError> {
        if matches!(self.state, State::Held(_)) {
            return Ok(());
        }
        self.adopt_leftover().map_err(RestoreError::Journal)?;
        self.release().await
    }

    /// Forget what is owed and leave OBS as it is, losing the only record of
    /// that layout. Does nothing while held.
    pub async fn discard(&mut self) -> Result<(), JournalError> {
        if matches!(self.state, State::Held(_)) {
            return Ok(());
        }
        if let Some(task) = &mut self.draining {
            let _ = task.await;
            self.draining = None;
        }
        self.journal.delete()?;
        self.state = State::Clean;
        Ok(())
    }

    /// Safe to call when clean, and again after a failure.
    pub async fn release(&mut self) -> Result<(), RestoreError> {
        // Dirty before the first await: dropping this future must not read as clean.
        let pristine = match std::mem::replace(&mut self.state, State::Clean) {
            State::Clean => return Ok(()),
            State::Held(held) => {
                let (pristine, draining) = held.release();
                self.draining = Some(draining);
                pristine
            }
            State::AwaitingRestore(pristine) => pristine,
        };
        self.state = State::AwaitingRestore(pristine.clone());
        if let Some(task) = &mut self.draining {
            let _ = task.await;
            self.draining = None;
        }
        restore(&pristine, &self.journal, &*self.obs).await?;
        self.state = State::Clean;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use lookit_core::InputName;
    use tokio::time::{sleep, timeout};

    use super::*;
    use crate::journal::tests::{TempDir, sample};

    const REFUSED: ObsError = ObsError::TimedOut;

    /// Records every write as it goes out. Each takes `delay`, and answers with
    /// the next scripted result, or `Ok`.
    struct Fake {
        journal: PathBuf,
        delay: Duration,
        answers: Mutex<VecDeque<Result<(), ObsError>>>,
        sent: Mutex<Vec<Frame>>,
        on_wire: AtomicUsize,
    }

    impl Fake {
        fn new(dir: &TempDir, delay_ms: u64) -> Arc<Self> {
            Arc::new(Self {
                journal: dir.path(),
                delay: Duration::from_millis(delay_ms),
                answers: Mutex::default(),
                sent: Mutex::default(),
                on_wire: AtomicUsize::new(0),
            })
        }

        fn answer(&self, answers: impl IntoIterator<Item = Result<(), ObsError>>) {
            self.answers.lock().unwrap().extend(answers);
        }

        fn frames(&self) -> Vec<Frame> {
            self.sent.lock().unwrap().clone()
        }

        /// The crop of each write, which identifies it. The restore is 0.
        fn sent(&self) -> Vec<f64> {
            let crop = |frame: &Frame| frame.scene_item_transform.crop_left;
            self.frames().iter().map(crop).collect()
        }
    }

    impl Obs for Fake {
        async fn set_transform(&self, frame: Frame) -> Result<(), ObsError> {
            assert!(self.journal.exists(), "a write with no journal on disk");
            assert_eq!(
                self.on_wire.fetch_add(1, Ordering::SeqCst),
                0,
                "two writes on the wire"
            );
            self.sent.lock().unwrap().push(frame);
            // Also runs when the caller drops this future halfway.
            struct OffWire<'a>(&'a AtomicUsize);
            impl Drop for OffWire<'_> {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            let _off = OffWire(&self.on_wire);
            sleep(self.delay).await;
            assert!(self.journal.exists(), "journal deleted before OBS answered");
            self.answers.lock().unwrap().pop_front().unwrap_or(Ok(()))
        }
    }

    fn crop(crop_left: f64) -> Transform {
        let mut transform = sample().transform;
        transform.crop_left = crop_left;
        transform
    }

    /// The whole write that puts [`sample`] back.
    fn restoring_sample() -> Frame {
        let pristine = sample();
        Frame::new(&pristine.scene, pristine.item_id, pristine.transform)
    }

    fn other() -> Pristine {
        Pristine {
            item_id: SceneItemId(9),
            input_name: InputName("terminal".into()),
            ..sample()
        }
    }

    /// The same item id in a different scene.
    fn elsewhere() -> Pristine {
        Pristine {
            scene: SceneName("Scene Terminal".into()),
            ..sample()
        }
    }

    fn cropped() -> Pristine {
        Pristine {
            transform: crop(400.0),
            ..sample()
        }
    }

    async fn settle() {
        sleep(Duration::from_secs(1)).await;
    }

    async fn wait(ms: u64) {
        sleep(Duration::from_millis(ms)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_newest_waiting_frame_follows_and_post_never_waits() {
        let dir = TempDir::new("coalesce");
        let obs = Fake::new(&dir, 50);
        let mut scope = DirtyScope::new(dir.journal(), obs.clone());
        scope.acquire(sample()).unwrap();
        let frames = scope.frames().unwrap();

        let start = tokio::time::Instant::now();
        frames.post(crop(1.0));
        assert_eq!(start.elapsed(), Duration::ZERO);
        wait(1).await;
        let pristine = sample();
        let posted = Frame::new(&pristine.scene, pristine.item_id, crop(1.0));
        assert_eq!(obs.frames(), [posted]);

        for left in [2.0, 3.0, 4.0] {
            frames.post(crop(left));
        }
        wait(1).await;
        assert_eq!(obs.sent(), [1.0], "one on the wire at a time");
        settle().await;
        assert_eq!(obs.sent(), [1.0, 4.0]);

        frames.post(crop(4.0));
        settle().await;
        assert_eq!(obs.sent(), [1.0, 4.0], "identical frames are skipped");
        frames.post(crop(5.0));
        settle().await;
        assert_eq!(obs.sent(), [1.0, 4.0, 5.0]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_frame_is_resent_even_if_identical() {
        let dir = TempDir::new("resend");
        let obs = Fake::new(&dir, 10);
        obs.answer([Err(REFUSED)]);
        let mut scope = DirtyScope::new(dir.journal(), obs.clone());
        scope.acquire(sample()).unwrap();
        let frames = scope.frames().unwrap();

        for _ in 0..3 {
            frames.post(crop(9.0));
            settle().await;
        }
        assert_eq!(obs.sent(), [9.0, 9.0]);
    }

    /// The Swift app's bug: the waiting frame went out after the restore.
    #[tokio::test(start_paused = true)]
    async fn a_waiting_frame_never_follows_the_restore() {
        let dir = TempDir::new("swift-bug");
        let obs = Fake::new(&dir, 50);
        let mut scope = DirtyScope::new(dir.journal(), obs.clone());
        scope.acquire(sample()).unwrap();
        scope.frames().unwrap().post(crop(200.0));
        wait(1).await;
        scope.frames().unwrap().post(crop(250.0));

        scope.release().await.unwrap();
        settle().await;
        assert_eq!(obs.sent(), [200.0, 250.0, 0.0]);
        assert_eq!(obs.frames().last(), Some(&restoring_sample()));
        assert!(!dir.path().exists());
        assert!(scope.pristine().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn the_restore_is_last_under_every_ordering() {
        let dir = TempDir::new("orderings");
        for delay in [0, 10, 50] {
            for gap in [0, 5, 60] {
                for failures in 0..8u8 {
                    let obs = Fake::new(&dir, delay);
                    obs.answer((0..3).map(|i| match failures & (1 << i) {
                        0 => Ok(()),
                        _ => Err(REFUSED),
                    }));
                    let mut scope = DirtyScope::new(dir.journal(), obs.clone());
                    for left in [1.0, 2.0] {
                        scope.acquire(sample()).unwrap();
                        scope.frames().unwrap().post(crop(left));
                        wait(gap).await;
                    }
                    // Fails when the restore draws a scripted refusal.
                    while scope.release().await.is_err() {
                        assert!(dir.path().exists() && scope.pristine().is_some());
                    }
                    let sent = obs.frames();
                    settle().await;
                    assert_eq!(obs.frames(), sent, "nothing after release");
                    assert_eq!(sent.last(), Some(&restoring_sample()));
                    assert!(!dir.path().exists());
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_journal_means_no_zoom() {
        let dir = TempDir::new("no-journal");
        fs::write(dir.0.join("file"), "").unwrap();
        let obs = Fake::new(&dir, 0);
        let journal = Journal::new(dir.0.join("file/restore.json"));
        let mut scope = DirtyScope::new(journal, obs.clone());
        // Refused at the read (ENOTDIR) before the write is tried.
        assert!(scope.acquire(sample()).is_err());
        assert!(scope.frames().is_none() && scope.pristine().is_none());

        fs::create_dir(dir.0.join("blocked")).unwrap();
        fs::create_dir(dir.0.join("blocked/restore.json.tmp")).unwrap();
        let journal = Journal::new(dir.0.join("blocked/restore.json"));
        let mut scope = DirtyScope::new(journal, obs.clone());
        assert!(matches!(
            scope.acquire(sample()),
            Err(JournalError::WriteFailed(_))
        ));
        assert!(scope.frames().is_none() && scope.pristine().is_none());
        assert_eq!(scope.release().await, Ok(()));
        assert!(obs.sent().is_empty(), "releasing when clean does nothing");
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_pristine_wins_and_a_second_item_is_refused() {
        let dir = TempDir::new("one-item");
        let obs = Fake::new(&dir, 0);
        obs.answer([Err(REFUSED)]);
        let mut scope = DirtyScope::new(dir.journal(), obs.clone());
        scope.acquire(sample()).unwrap();
        assert_eq!(dir.journal().read(), Ok(Some(sample())));

        let still_held = Some(JournalError::StillHeld(InputName("chrome".into())));
        for awaiting_restore in [false, true] {
            scope.acquire(cropped()).unwrap();
            assert_eq!(scope.pristine(), Some(&sample()));
            assert_eq!(dir.journal().read(), Ok(Some(sample())));
            assert_eq!(scope.acquire(other()).err(), still_held);
            assert_eq!(scope.acquire(elsewhere()).err(), still_held);
            if !awaiting_restore {
                assert_eq!(scope.release().await, Err(RestoreError::Obs(REFUSED)));
                assert_eq!(scope.acquire(other()).err(), still_held);
                assert_eq!(scope.acquire(elsewhere()).err(), still_held);
            }
        }
        scope.release().await.unwrap();
        scope.acquire(other()).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_journal_left_behind_is_not_overwritten() {
        let dir = TempDir::new("left-behind");
        let obs = Fake::new(&dir, 0);
        dir.journal().write(&sample()).unwrap();
        let mut scope = DirtyScope::new(dir.journal(), obs.clone());
        assert!(matches!(
            scope.acquire(other()),
            Err(JournalError::StillHeld(_))
        ));
        scope.acquire(cropped()).unwrap();
        assert_eq!(dir.journal().read(), Ok(Some(sample())));
    }

    #[tokio::test(start_paused = true)]
    async fn a_journal_that_cannot_be_deleted_keeps_the_scope_dirty() {
        let dir = TempDir::new("undeletable");
        let obs = Fake::new(&dir, 0);
        let mut scope = DirtyScope::new(dir.journal(), obs.clone());
        scope.acquire(sample()).unwrap();
        // A directory where the file was cannot be removed as a file.
        fs::remove_file(dir.path()).unwrap();
        fs::create_dir(dir.path()).unwrap();

        let failed = scope.release().await.unwrap_err();
        assert!(matches!(
            failed,
            RestoreError::Journal(JournalError::DeleteFailed(_))
        ));
        assert!(failed.message().starts_with("Layout restored"));
        assert_eq!(scope.pristine(), Some(&sample()));

        fs::remove_dir(dir.path()).unwrap();
        dir.journal().write(&sample()).unwrap();
        assert_eq!(scope.release().await, Ok(()));
        assert!(scope.pristine().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_release_dropped_halfway_stays_dirty() {
        let dir = TempDir::new("dropped");
        // Dropped while draining (30ms in) and while restoring (120ms in).
        for limit in [30, 120] {
            for reacquire in [false, true] {
                let obs = Fake::new(&dir, 50);
                let mut scope = DirtyScope::new(dir.journal(), obs.clone());
                scope.acquire(sample()).unwrap();
                scope.frames().unwrap().post(crop(1.0));
                wait(1).await;
                scope.frames().unwrap().post(crop(2.0));

                let limit = Duration::from_millis(limit);
                assert!(timeout(limit, scope.release()).await.is_err());
                assert_eq!(scope.pristine(), Some(&sample()));
                assert!(scope.frames().is_none());
                assert!(dir.path().exists());

                if reacquire {
                    scope.acquire(cropped()).unwrap();
                    scope.frames().unwrap().post(crop(3.0));
                }
                scope.release().await.unwrap();
                settle().await;
                assert_eq!(obs.frames().last(), Some(&restoring_sample()));
                assert!(!dir.path().exists());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn discard_forgets_only_what_is_not_held_and_lets_no_frame_follow() {
        let dir = TempDir::new("discard");
        let obs = Fake::new(&dir, 50);
        let mut scope = DirtyScope::new(dir.journal(), obs.clone());
        scope.acquire(sample()).unwrap();
        assert_eq!(scope.discard().await, Ok(()));
        assert!(dir.path().exists() && scope.frames().is_some(), "held");

        scope.frames().unwrap().post(crop(1.0));
        wait(1).await;
        scope.frames().unwrap().post(crop(2.0));
        // Dropped mid-drain, so a frame is still waiting.
        let limit = Duration::from_millis(30);
        assert!(timeout(limit, scope.release()).await.is_err());

        assert_eq!(scope.discard().await, Ok(()));
        assert!(scope.pristine().is_none() && !dir.path().exists());
        let sent = obs.sent();
        settle().await;
        assert_eq!(obs.sent(), sent, "nothing lands after it");
        assert_eq!(sent, [1.0, 2.0], "and nothing is restored");
    }

    #[tokio::test(start_paused = true)]
    async fn restore_at_launch() {
        let dir = TempDir::new("launch");
        let obs = Fake::new(&dir, 10);
        let mut scope = DirtyScope::new(dir.journal(), obs.clone());

        assert_eq!(scope.restore_leftover().await, Ok(()));
        assert!(obs.sent().is_empty());

        fs::write(dir.path(), "not JSON").unwrap();
        assert!(matches!(
            scope.restore_leftover().await,
            Err(RestoreError::Journal(JournalError::Corrupt(_)))
        ));
        assert!(dir.path().exists() && obs.sent().is_empty());

        for on_quit in [false, true] {
            dir.journal().write(&sample()).unwrap();
            obs.answer([Err(REFUSED), Err(REFUSED)]);
            // The second call retries: a refusal must not read as done.
            for _ in 0..2 {
                assert_eq!(
                    scope.restore_leftover().await,
                    Err(RestoreError::Obs(REFUSED))
                );
                assert_eq!(scope.pristine(), Some(&sample()));
                assert_eq!(dir.journal().read(), Ok(Some(sample())));
            }

            let retried = if on_quit {
                scope.release().await
            } else {
                scope.restore_leftover().await
            };
            assert_eq!(retried, Ok(()));
            assert!(scope.pristine().is_none() && !dir.path().exists());
        }
        assert_eq!(obs.frames(), vec![restoring_sample(); 6]);
    }

    #[tokio::test(start_paused = true)]
    async fn restore_leftover_leaves_a_held_item_alone() {
        let dir = TempDir::new("leftover-while-held");
        let obs = Fake::new(&dir, 0);
        let mut scope = DirtyScope::new(dir.journal(), obs.clone());
        scope.acquire(sample()).unwrap();

        assert_eq!(scope.restore_leftover().await, Ok(()));
        assert!(obs.sent().is_empty() && scope.frames().is_some());
        assert_eq!(dir.journal().read(), Ok(Some(sample())));
    }
}
