//! The session without a UI. It reframes a real scene item in OBS.

use std::io::{self, BufRead as _};
use std::sync::Arc;

use lookit::config::{self, ConfigLoad};
use lookit::journal::Journal;
use lookit::obs::{ObsClient, ObsSettings};
use lookit::session::{self, Command, Parts, Snapshot, status};
use lookit_core::InputName;
use tokio::sync::{mpsc, watch};

const HELP: &str = "+ zoom in, - zoom out, 0 reset, c <name> chooses a capture, q quits";

#[cfg(target_os = "macos")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = config::default_dir().ok_or("no home directory")?;
    let (config, warnings) = match config::load(&dir.join("config.json")) {
        ConfigLoad::Loaded(config, warnings) => (config, warnings),
        ConfigLoad::Seeded(config) => (config, Vec::new()),
        ConfigLoad::Rejected(reason) => {
            eprintln!("config: {reason}; using the defaults");
            Default::default()
        }
    };
    for warning in warnings {
        eprintln!("{}: {}", warning.key, warning.detail);
    }

    let (commands, command_rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        // End of input drops the sender, which quits.
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            let command = match line.trim() {
                "+" => Command::ZoomIn,
                "-" => Command::ZoomOut,
                "0" => Command::Reset,
                "q" => Command::Quit,
                "" => continue,
                other => match other.strip_prefix("c ") {
                    Some(name) => Command::Choose(InputName(name.trim().into())),
                    None => {
                        println!("{HELP}");
                        continue;
                    }
                },
            };
            if commands.send(command).is_err() {
                break;
            }
        }
    });
    println!("{HELP}");
    println!("Quitting restores your layout. Ctrl-C does not: the next run does.");

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let (obs, events, connection) = ObsClient::start(ObsSettings {
            host: config.obs.host.clone(),
            port: u16::try_from(config.obs.port)?,
            password: config.obs.password.clone(),
        });
        let parts = Parts {
            obs: Arc::new(obs),
            events,
            connection,
            tracker: lookit::tracker::macos::MacTracker,
            journal: Journal::new(dir.join("restore.json")),
            config,
        };
        let (snapshot_tx, mut snapshots) = watch::channel(Snapshot::default());
        let print = async {
            while snapshots.changed().await.is_ok() {
                let snapshot = snapshots.borrow_and_update().clone();
                let target = match &snapshot.target {
                    Some(Ok(name)) => name.0.as_str(),
                    _ => "-",
                };
                let said = status(&snapshot).unwrap_or_else(|| "ready".into());
                println!("{target} {}x | {said}", snapshot.zoom);
            }
        };
        // `print` ends once the session drops its sender.
        tokio::join!(session::run(parts, command_rx, snapshot_tx), print);
        Ok(())
    })
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("only macOS has a tracker so far");
}
