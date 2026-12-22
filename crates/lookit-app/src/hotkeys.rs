//! The config's keys as global hotkeys.

use lookit::config::{ConfigWarning, Keybinding, Keys, keybindings};
use lookit::session::Command;
use rune::{AppHandle, ShortcutError, ShortcutId};
use tokio::sync::mpsc;

use crate::State;

/// What registers a hotkey, so the wiring is tested without a running app.
pub trait Registrar {
    fn unregister_all(&mut self);
    fn register(&mut self, binding: Keybinding, command: Command) -> Result<(), ShortcutError>;
}

/// Only works on the app thread.
pub struct Live<'a> {
    pub handle: AppHandle<State>,
    pub commands: mpsc::UnboundedSender<Command>,
    pub registered: &'a mut Vec<ShortcutId>,
}

impl Registrar for Live<'_> {
    fn unregister_all(&mut self) {
        for id in self.registered.drain(..) {
            if let Err(error) = self.handle.unregister_shortcut(id) {
                eprintln!("lookit: could not unregister a hotkey: {error}");
            }
        }
    }

    fn register(&mut self, binding: Keybinding, command: Command) -> Result<(), ShortcutError> {
        let commands = self.commands.clone();
        let shortcut = binding.to_string().parse()?;
        let id = self.handle.register_shortcut(shortcut, move |_, _| {
            let _ = commands.send(command.clone());
        })?;
        self.registered.push(id);
        Ok(())
    }
}

/// The keys registered now, and what was refused.
#[derive(Default)]
pub struct Installed {
    /// `None` until the first install.
    keys: Option<Keys>,
    pub warnings: Vec<ConfigWarning>,
}

impl Installed {
    /// Installs when the keys differ, or on `retry` when something was refused:
    /// the app that owned the chord may be gone.
    pub fn update(&mut self, keys: &Keys, retry: bool, registrar: &mut impl Registrar) {
        if self.keys.as_ref() != Some(keys) || (retry && !self.warnings.is_empty()) {
            self.warnings = install_hotkeys(keys, registrar);
            self.keys = Some(keys.clone());
        }
    }
}

/// Replaces whatever was registered. One bad or refused key costs only itself.
pub fn install_hotkeys(keys: &Keys, registrar: &mut impl Registrar) -> Vec<ConfigWarning> {
    registrar.unregister_all();
    let (bindings, mut warnings) = keybindings(keys);
    for (binding, command, name, text) in [
        (bindings.zoom_in, Command::ZoomIn, "zoomIn", &keys.zoom_in),
        (
            bindings.zoom_out,
            Command::ZoomOut,
            "zoomOut",
            &keys.zoom_out,
        ),
        (bindings.reset, Command::Reset, "reset", &keys.reset),
    ] {
        let Some(binding) = binding else { continue };
        if let Err(error) = registrar.register(binding, command) {
            let why = match error {
                ShortcutError::Conflict => "already in use, maybe by another app".into(),
                other => other.to_string(),
            };
            warnings.push(ConfigWarning {
                key: format!("keys.{name}"),
                detail: format!("the system refused {text:?}: {why}"),
            });
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use lookit::config::{Modifiers, parse_keybinding};
    use rune::Shortcut;

    use super::*;

    #[derive(Default)]
    struct Recorded {
        registered: Vec<(Keybinding, Command)>,
        unregisters: usize,
        refusing: Option<Keybinding>,
    }

    impl Registrar for Recorded {
        fn unregister_all(&mut self) {
            self.unregisters += 1;
            self.registered.clear();
        }

        fn register(&mut self, binding: Keybinding, command: Command) -> Result<(), ShortcutError> {
            if self.refusing == Some(binding) {
                return Err(ShortcutError::Conflict);
            }
            self.registered.push((binding, command));
            Ok(())
        }
    }

    fn commands(recorded: &Recorded) -> Vec<Command> {
        recorded.registered.iter().map(|r| r.1.clone()).collect()
    }

    fn keys() -> Keys {
        Keys {
            zoom_in: "cmd+opt+=".into(),
            zoom_out: "cmd+opt+-".into(),
            reset: "cmd+opt+0".into(),
        }
    }

    #[test]
    fn each_key_gets_its_own_command_and_installing_again_replaces() {
        let mut fake = Recorded::default();
        assert_eq!(install_hotkeys(&keys(), &mut fake), []);
        assert_eq!(fake.unregisters, 1, "installing first clears");
        assert_eq!(install_hotkeys(&keys(), &mut fake), []);
        assert_eq!(fake.unregisters, 2);
        assert_eq!(
            commands(&fake),
            [Command::ZoomIn, Command::ZoomOut, Command::Reset]
        );
    }

    #[test]
    fn a_typo_disables_only_itself() {
        let keys = Keys {
            zoom_out: "gibberish".into(),
            ..keys()
        };
        let mut fake = Recorded::default();
        let warnings = install_hotkeys(&keys, &mut fake);
        assert_eq!(commands(&fake), [Command::ZoomIn, Command::Reset]);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].key, "keys.zoomOut");
    }

    #[test]
    fn a_refused_key_says_why_and_keeps_the_others() {
        let mut fake = Recorded {
            refusing: parse_keybinding("cmd+opt+="),
            ..Recorded::default()
        };
        let warnings = install_hotkeys(&keys(), &mut fake);
        assert_eq!(commands(&fake), [Command::ZoomOut, Command::Reset]);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].key, "keys.zoomIn");
        assert!(warnings[0].detail.contains("already in use"));
    }

    #[test]
    fn only_changed_keys_register_again() {
        let mut fake = Recorded::default();
        let mut installed = Installed::default();
        installed.update(&keys(), false, &mut fake);
        installed.update(&keys(), false, &mut fake);
        installed.update(&keys(), true, &mut fake);
        assert_eq!(fake.unregisters, 1, "nothing refused, nothing to retry");

        let changed = Keys {
            reset: "shift+a".into(),
            ..keys()
        };
        installed.update(&changed, false, &mut fake);
        assert_eq!(fake.unregisters, 2);
        assert_eq!(fake.registered[2].0.to_string(), "shift+a");
    }

    #[test]
    fn a_refused_key_is_retried_only_on_request() {
        let mut fake = Recorded {
            refusing: parse_keybinding("cmd+opt+="),
            ..Recorded::default()
        };
        let mut installed = Installed::default();
        installed.update(&keys(), false, &mut fake);
        // The other app quits.
        fake.refusing = None;
        installed.update(&keys(), false, &mut fake);
        assert_eq!((fake.unregisters, installed.warnings.len()), (1, 1));

        installed.update(&keys(), true, &mut fake);
        assert_eq!(installed.warnings, []);
        assert_eq!(fake.registered.len(), 3);
    }

    #[test]
    fn rune_parses_every_key_the_config_accepts() {
        // Every one character key, and every named one.
        let named = ["space", "enter", "tab", "escape", "left", "right", "down"];
        let names = (' '..='~')
            .map(String::from)
            .chain(named.map(String::from))
            .chain(["up".into()])
            .chain((1..=12).map(|n| format!("f{n}")));
        let cmd = Modifiers {
            cmd: true,
            ..Modifiers::default()
        };
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        let mut seen = std::collections::HashSet::new();
        for name in names {
            for (prefix, modifiers) in [("cmd", cmd), ("shift", shift)] {
                let Some(binding) = parse_keybinding(&format!("{prefix}+{name}")) else {
                    continue;
                };
                assert_eq!(binding.modifiers, modifiers);
                let text = binding.to_string();
                assert!(text.parse::<Shortcut>().is_ok(), "{text}");
                seen.insert((prefix, binding.key));
            }
        }
        assert_eq!(seen.len(), 2 * 67, "the config's key list, both ways");
    }
}
