//! The menubar app. Rune's thread only draws Snapshots and sends Commands; the
//! session owns everything else, on its own thread.

// Without this a release build opens a console window on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod hotkeys;
#[cfg_attr(target_os = "linux", path = "no_hud.rs")]
mod hud;
mod icon;
mod menu;
/// What the app needs of the platform.
#[cfg_attr(target_os = "macos", path = "mac.rs")]
#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(target_os = "linux", path = "linux.rs")]
mod native;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use lookit::config::{self, ConfigWatcher};
use lookit::journal::Journal;
use lookit::obs::ObsClient;
use lookit::session::{self, Command, Parts, Snapshot, read_config};
use rune::{App, AppHandle, AppSpec, ShortcutId, Tray, TrayEvent, TrayItem, TraySpec, el};
use tokio::sync::{mpsc, watch};

#[derive(Default)]
struct State {
    tray: Option<Tray>,
    menu: Vec<TrayItem>,
    hotkeys: hotkeys::Installed,
    shortcuts: Vec<ShortcutId>,
    /// The last Snapshot drawn.
    drawn: Snapshot,
}

/// The session ending, by return or by panic, ends the app.
struct QuitOnDrop(AppHandle<State>);

impl Drop for QuitOnDrop {
    fn drop(&mut self) {
        self.0.quit();
    }
}

fn main() {
    let Some(dir) = config::default_dir() else {
        eprintln!("lookit: no home directory");
        std::process::exit(1);
    };
    let app = App::new(AppSpec::new(
        "Lookit",
        (100.0, 100.0),
        State::default,
        |_, _| el(),
    ))
    .windowless()
    .accessory()
    // The config and the Swift app take "shift+a".
    .allow_unmodified_shortcuts();
    let handle = app.handle();
    let (commands, command_rx) = mpsc::unbounded_channel();

    // Queued first, so it runs before any Snapshot is drawn.
    let (quitter, sender) = (handle.clone(), commands.clone());
    let file = dir.join("config.json");
    handle.update(move |state, _| show_tray(state, quitter, sender, file));

    let hud = hud::start(&handle, commands.clone());
    std::thread::spawn(move || run_session(&dir, handle, commands, command_rx, hud));
    // On macOS this does not return: Rune ends the process.
    app.run();
}

fn show_tray(
    state: &mut State,
    handle: AppHandle<State>,
    commands: mpsc::UnboundedSender<Command>,
    config: PathBuf,
) {
    state.menu = menu::menu_items(&Snapshot::default(), &[]);
    let spec = TraySpec::new("dev.lookit.app", "Lookit", icon::icon())
        .tooltip("Lookit")
        // Linux panels recolour a named icon to suit themselves, but not pixels.
        .icon_name("zoom-in-symbolic")
        .menu(state.menu.clone())
        .menu_on_primary_click(true);
    // Runs on the main thread, so it only hands work on.
    let tray = Tray::new(spec, move |event| match event {
        TrayEvent::Menu(id) if id == menu::EDIT => edit(config.clone()),
        TrayEvent::Menu(id) => {
            if let Some(command) = menu::command(&id) {
                // "Reload config" also retries a refused hotkey, which no
                // change to the file would.
                if command == Command::ReloadConfig {
                    let (registrar, sender) = (handle.clone(), commands.clone());
                    handle.update_if(move |state, _| {
                        sync(state, true, registrar, sender);
                        false
                    });
                }
                let quitting = command == Command::Quit;
                // With no session left to restore anything, just leave.
                if commands.send(command).is_err() && quitting {
                    handle.quit();
                }
            }
        }
        TrayEvent::HostChanged(false) => eprintln!("lookit: no tray host, hotkeys still work"),
        _ => {}
    });
    match tray {
        Ok(tray) => {
            if tray.host_shown() == Some(false) {
                eprintln!("lookit: no tray host, hotkeys still work");
            }
            state.tray = Some(tray);
        }
        Err(error) => eprintln!("lookit: no tray, hotkeys still work: {error}"),
    }
}

fn edit(config: PathBuf) {
    std::thread::spawn(move || {
        if let Err(error) = native::edit(config) {
            eprintln!("lookit: could not open the config: {error}");
        }
    });
}

fn run_session(
    dir: &Path,
    handle: AppHandle<State>,
    commands: mpsc::UnboundedSender<Command>,
    command_rx: mpsc::UnboundedReceiver<Command>,
    hud: hud::HudEnd,
) {
    let _quit = QuitOnDrop(handle.clone());
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return eprintln!("lookit: could not start: {error}"),
    };
    runtime.block_on(async {
        let config_path = dir.join("config.json");
        // Before the load, so no edit is missed.
        let watcher = ConfigWatcher::new(config_path.clone());
        let (config, warnings) =
            read_config(&config_path).unwrap_or_else(|refused| (Default::default(), vec![refused]));
        let (obs, events, connection) = ObsClient::start((&config.obs).into());
        let obs = Arc::new(obs);
        let parts = Parts {
            obs: obs.clone(),
            events,
            connection,
            tracker: lookit::tracker::native(),
            journal: Journal::new(dir.join("restore.json")),
            config,
            warnings,
            config_path,
            watcher,
        };
        let (snapshot_tx, mut snapshots) = watch::channel(Snapshot::default());
        let previews = hud.show_previews(obs, snapshots.clone());
        let forward = async {
            while snapshots.changed().await.is_ok() {
                let snapshot = snapshots.borrow_and_update().clone();
                hud.draw(snapshot.clone());
                let (registrar, sender) = (handle.clone(), commands.clone());
                handle.update_if(move |state, _| {
                    draw(state, snapshot, registrar, sender);
                    // There is no view to redraw.
                    false
                });
            }
        };
        // The rest end once the session drops its sender.
        tokio::join!(
            session::run(parts, command_rx, snapshot_tx),
            previews,
            forward,
        );
    });
}

fn draw(
    state: &mut State,
    snapshot: Snapshot,
    handle: AppHandle<State>,
    commands: mpsc::UnboundedSender<Command>,
) {
    log(&state.drawn, &snapshot);
    state.drawn = snapshot;
    sync(state, false, handle, commands);
}

/// Bring the hotkeys and the menu in line with the last Snapshot.
fn sync(
    state: &mut State,
    retry: bool,
    handle: AppHandle<State>,
    commands: mpsc::UnboundedSender<Command>,
) {
    let mut registrar = hotkeys::Live {
        handle,
        commands,
        registered: &mut state.shortcuts,
    };
    let before = state.hotkeys.warnings.clone();
    // Zoom cannot work on Wayland, and asking for hotkeys there shows a prompt.
    #[cfg(target_os = "linux")]
    let wanted = !lookit::tracker::x11::is_wayland();
    #[cfg(not(target_os = "linux"))]
    let wanted = true;
    if wanted {
        state
            .hotkeys
            .update(&state.drawn.keys, retry, &mut registrar);
    }
    for warning in &state.hotkeys.warnings {
        if !before.contains(warning) {
            eprintln!("lookit: ⚠ {}: {}", warning.key, warning.detail);
        }
    }
    let menu = menu::menu_items(&state.drawn, &state.hotkeys.warnings);
    if menu != state.menu {
        if let Some(tray) = &state.tray {
            tray.set_menu(menu.clone());
        }
        state.menu = menu;
    }
}

/// One line per change.
fn log(last: &Snapshot, next: &Snapshot) {
    if last.connection != next.connection {
        eprintln!("lookit: {}", next.connection.message());
    }
    if last.target != next.target {
        match &next.target {
            Some(Ok(name)) => eprintln!("lookit: target {}", name.0),
            Some(Err(reason)) => eprintln!("lookit: no target, {}", reason.message()),
            None => {}
        }
    }
    for warning in &next.warnings {
        if !last.warnings.contains(warning) {
            eprintln!("lookit: ⚠ {}: {}", warning.key, warning.detail);
        }
    }
}
