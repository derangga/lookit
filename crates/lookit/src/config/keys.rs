//! §6 Boundary: a hotkey string from config -> a key combination.
//!
//! "cmd+opt+=" is untrusted text; this is where it becomes a trusted value.

use std::fmt;

use super::{ConfigWarning, Keys};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    pub cmd: bool,
    pub ctrl: bool,
    pub opt: bool,
    pub shift: bool,
}

/// `Display` is the canonical text Rune parses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Keybinding {
    pub modifiers: Modifiers,
    pub key: &'static str,
}

impl fmt::Display for Keybinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let m = self.modifiers;
        for (held, name) in [
            (m.cmd, "cmd"),
            (m.ctrl, "ctrl"),
            (m.opt, "opt"),
            (m.shift, "shift"),
        ] {
            if held {
                write!(f, "{name}+")?;
            }
        }
        f.write_str(self.key)
    }
}

/// Deliberately not exhaustive: an unknown key produces a warning the user can
/// see and fix.
const KEYS: &[&str] = &[
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s",
    "t", "u", "v", "w", "x", "y", "z", "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "=", "-",
    "[", "]", "\\", ";", "'", ",", ".", "/", "`", "space", "enter", "tab", "escape", "left",
    "right", "down", "up", "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11",
    "f12",
];

/// `None` for anything unrecognised, and for a global hotkey with no modifier.
pub fn parse_keybinding(text: &str) -> Option<Keybinding> {
    let text = text.to_lowercase();
    let mut parts: Vec<&str> = text.split('+').map(str::trim).collect();
    let last = parts.pop()?;

    let mut modifiers = Modifiers::default();
    for token in parts.iter().filter(|t| !t.is_empty()) {
        let flag = match *token {
            "cmd" | "command" | "⌘" => &mut modifiers.cmd,
            "ctrl" | "control" | "⌃" => &mut modifiers.ctrl,
            "opt" | "option" | "alt" | "⌥" => &mut modifiers.opt,
            "shift" | "⇧" => &mut modifiers.shift,
            _ => return None,
        };
        *flag = true;
    }

    // Rune takes neither "+" nor "_", so each becomes the key it shares. A
    // trailing "+", as in "cmd+opt++", leaves the last part empty.
    let name = match last {
        "" if !parts.is_empty() => "=",
        "+" => "=",
        "_" => "-",
        "return" => "enter",
        "esc" => "escape",
        other => other,
    };
    let key = KEYS.iter().find(|k| **k == name)?;

    (modifiers != Modifiers::default()).then_some(Keybinding { modifiers, key })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keybindings {
    pub zoom_in: Option<Keybinding>,
    pub zoom_out: Option<Keybinding>,
    pub reset: Option<Keybinding>,
}

/// A bad binding is dropped on its own, so one typo cannot disable the others.
pub fn keybindings(keys: &Keys) -> (Keybindings, Vec<ConfigWarning>) {
    let mut warnings = Vec::new();
    let mut parse = |text: &str, name: &str| {
        let binding = parse_keybinding(text);
        if binding.is_none() {
            warnings.push(ConfigWarning::new(
                format!("keys.{name}"),
                format!("unrecognised combination {text:?}"),
            ));
        }
        binding
    };
    let bindings = Keybindings {
        zoom_in: parse(&keys.zoom_in, "zoomIn"),
        zoom_out: parse(&keys.zoom_out, "zoomOut"),
        reset: parse(&keys.reset, "reset"),
    };
    (bindings, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(input: &str) -> Option<String> {
        parse_keybinding(input).map(|b| b.to_string())
    }

    #[test]
    fn parses_to_the_canonical_text() {
        for (input, expected) in [
            ("cmd+opt+=", "cmd+opt+="),
            ("CMD+OPT+0", "cmd+opt+0"),
            ("⌘+⌥+0", "cmd+opt+0"),
            (" cmd + opt + 0 ", "cmd+opt+0"),
            ("alt+command+0", "cmd+opt+0"),
            ("cmd+opt++", "cmd+opt+="),
            ("cmd+opt+_", "cmd+opt+-"),
            ("ctrl+alt+shift+-", "ctrl+opt+shift+-"),
            ("⌃+⇧+up", "ctrl+shift+up"),
            ("control+option+return", "ctrl+opt+enter"),
            ("cmd+esc", "cmd+escape"),
        ] {
            assert_eq!(text(input).as_deref(), Some(expected), "{input}");
        }
    }

    #[test]
    fn rejects_what_it_cannot_register() {
        for input in ["cmd+opt+£", "hyper+z", "z", "+", ""] {
            assert_eq!(parse_keybinding(input), None, "{input}");
        }
    }

    #[test]
    fn one_bad_binding_does_not_disable_the_others() {
        let keys = Keys {
            zoom_out: "nonsense".into(),
            ..Keys::default()
        };
        let (bindings, warnings) = keybindings(&keys);
        assert!(bindings.zoom_in.is_some() && bindings.reset.is_some());
        assert_eq!(bindings.zoom_out, None);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].key, "keys.zoomOut");
    }

    #[test]
    fn the_default_bindings_all_parse() {
        assert_eq!(keybindings(&Keys::default()).1, []);
    }
}
