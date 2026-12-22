//! Read-only: connect to OBS, print the scene list, exit.
//!
//! `cargo run -p lookit --example scenes [host [port]]`, falling back to
//! `OBS_HOST` and `OBS_PORT`. The password comes from `OBS_PASSWORD` only, so it
//! stays out of shell history and `ps`.

use lookit::obs::{Connection, NoBody, ObsClient, ObsSettings, SceneListResponse};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let mut setting = |var: &str, default: &str| {
        args.next()
            .or_else(|| std::env::var(var).ok())
            .unwrap_or_else(|| default.into())
    };
    let settings = ObsSettings {
        host: setting("OBS_HOST", "127.0.0.1"),
        port: setting("OBS_PORT", "4455")
            .parse()
            .map_err(|_| "the port is not a number")?,
        password: std::env::var("OBS_PASSWORD").unwrap_or_default(),
    };

    let (client, _events, mut state) = ObsClient::start(settings);
    let outcome = state
        .wait_for(|s| !matches!(s, Connection::Connecting) && *s != NOT_STARTED)
        .await
        .map_err(|_| "the connection task ended")?
        .clone();
    if !outcome.is_usable() {
        return Err(outcome.message());
    }

    let list: SceneListResponse = client
        .call("GetSceneList", NoBody {})
        .await
        .map_err(|error| format!("{error:?}"))?;
    let current = list.current();
    for scene in list.names() {
        let mark = if current.as_ref() == Some(&scene) {
            "*"
        } else {
            " "
        };
        println!("{mark} {}", scene.0);
    }
    Ok(())
}

const NOT_STARTED: Connection = Connection::Disconnected(lookit::obs::DisconnectReason::NotStarted);
