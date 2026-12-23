//! Linux has no way to keep a window out of a recording, so there is no HUD
//! (invariant 4). The tray and the hotkeys do the same work.

use std::sync::Arc;

use lookit::obs::ObsClient;
use lookit::session::{Command, Snapshot};
use rune::AppHandle;
use tokio::sync::{mpsc, watch};

use crate::State;

pub struct HudEnd;

pub fn start(_: &AppHandle<State>, _: mpsc::UnboundedSender<Command>) -> HudEnd {
    HudEnd
}

impl HudEnd {
    pub fn draw(&self, _: Snapshot) {}
    pub async fn show_previews(&self, _: Arc<ObsClient>, _: watch::Receiver<Snapshot>) {}
}
