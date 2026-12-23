//! The session without a UI. It reframes a real scene item in OBS.

#![cfg_attr(not(any(target_os = "macos", windows)), allow(unused))]

use std::io::{self, BufRead as _};
use std::sync::Arc;

use lookit::config::{self, ConfigWatcher};
use lookit::journal::Journal;
use lookit::obs::ObsClient;
use lookit::session::{self, Command, Parts, Snapshot, read_config, status};
use lookit_core::InputName;
use tokio::sync::{mpsc, watch};

const HELP: &str = "+ zoom in, - zoom out, 0 reset, c <name> chooses a capture, q quits";

#[cfg(any(target_os = "macos", windows))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = config::default_dir().ok_or("no home directory")?;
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
        let config_path = dir.join("config.json");
        let watcher = ConfigWatcher::new(config_path.clone());
        let (config, warnings) =
            read_config(&config_path).unwrap_or_else(|refused| (Default::default(), vec![refused]));
        for warning in &warnings {
            eprintln!("{}: {}", warning.key, warning.detail);
        }
        let (obs, events, connection) = ObsClient::start((&config.obs).into());
        let parts = Parts {
            obs: Arc::new(obs),
            events,
            connection,
            tracker: lookit::tracker::NativeTracker,
            journal: Journal::new(dir.join("restore.json")),
            config,
            warnings,
            config_path,
            watcher,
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
    });
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn main() {
    eprintln!("only macOS and Windows have a tracker so far");
}
