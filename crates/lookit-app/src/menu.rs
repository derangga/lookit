//! The tray menu as a value.

use lookit::config::{ConfigWarning, keybindings};
use lookit::resolve::UnresolvedReason;
use lookit::session::{Command, Snapshot, status};
use lookit_core::InputName;
use rune::TrayItem;

/// The one pick that is not a Command.
pub const EDIT: &str = "edit";
const CHOOSE: &str = "choose:";

pub fn command(id: &str) -> Option<Command> {
    Some(match id {
        "zoomIn" => Command::ZoomIn,
        "zoomOut" => Command::ZoomOut,
        "reset" => Command::Reset,
        "discard" => Command::DiscardSavedLayout,
        "reload" => Command::ReloadConfig,
        "quit" => Command::Quit,
        other => Command::Choose(InputName(other.strip_prefix(CHOOSE)?.into())),
    })
}

fn said(snapshot: &Snapshot) -> String {
    status(snapshot).unwrap_or_else(|| match &snapshot.target {
        Some(Ok(name)) => format!("Connected · {} · {}x", name.0, snapshot.zoom),
        _ => "Connected to OBS".into(),
    })
}

fn label(id: impl Into<String>, text: impl Into<String>) -> TrayItem {
    TrayItem::action(id, text).enabled(false)
}

pub fn menu_items(snapshot: &Snapshot, hotkey_warnings: &[ConfigWarning]) -> Vec<TrayItem> {
    let mut items = vec![label("status", said(snapshot)), TrayItem::Separator];

    let (bindings, _) = keybindings(&snapshot.keys);
    for (id, text, binding) in [
        ("zoomIn", "Zoom in", bindings.zoom_in),
        ("zoomOut", "Zoom out", bindings.zoom_out),
        ("reset", "Reset", bindings.reset),
    ] {
        // A refused chord is not bound, so it is not shown.
        let refused = hotkey_warnings
            .iter()
            .any(|w| w.key.strip_prefix("keys.") == Some(id));
        let shortcut = binding
            .filter(|_| !refused)
            .and_then(|binding| binding.to_string().parse().ok());
        let item = TrayItem::action(id, text);
        items.push(match shortcut {
            Some(shortcut) => item.key_equivalent(shortcut),
            None => item,
        });
    }

    if let Some(Err(UnresolvedReason::Ambiguous(names))) = &snapshot.target {
        items.push(TrayItem::Separator);
        items.extend(names.iter().map(|name| {
            TrayItem::action(format!("{CHOOSE}{}", name.0), format!("Zoom {}", name.0))
        }));
    }

    let warnings = snapshot.warnings.iter().chain(hotkey_warnings);
    for (index, warning) in warnings.enumerate() {
        if index == 0 {
            items.push(TrayItem::Separator);
        }
        let text = format!("⚠ {}: {}", warning.key, warning.detail);
        items.push(label(format!("warning:{index}"), text));
    }

    items.push(TrayItem::Separator);
    // A submenu, so it takes two clicks: this loses the user's original layout.
    if snapshot.discardable {
        let sure = TrayItem::action("discard", "Discard it and keep the capture as it is now");
        items.push(TrayItem::submenu("Discard saved layout…", [sure]));
    }
    items.extend([
        TrayItem::action(EDIT, "Edit config…"),
        TrayItem::action("reload", "Reload config"),
        TrayItem::action("quit", "Quit Lookit"),
    ]);
    items
}

#[cfg(test)]
mod tests {
    use lookit::obs::{Connection, DisconnectReason};

    use super::*;

    fn ready() -> Snapshot {
        Snapshot {
            connection: Connection::Identified,
            target: Some(Ok(InputName("chrome".into()))),
            zoom: 1.5,
            ..Snapshot::default()
        }
    }

    fn bound(id: &str, text: &str, chord: &str) -> TrayItem {
        TrayItem::action(id, text).key_equivalent(chord.parse().unwrap())
    }

    fn zooms() -> [TrayItem; 3] {
        let modifiers = if cfg!(target_os = "macos") {
            "cmd+opt"
        } else {
            "ctrl+alt+shift"
        };
        [
            bound("zoomIn", "Zoom in", &format!("{modifiers}+=")),
            bound("zoomOut", "Zoom out", &format!("{modifiers}+-")),
            bound("reset", "Reset", &format!("{modifiers}+0")),
        ]
    }

    fn tail() -> [TrayItem; 4] {
        [
            TrayItem::Separator,
            TrayItem::action("edit", "Edit config…"),
            TrayItem::action("reload", "Reload config"),
            TrayItem::action("quit", "Quit Lookit"),
        ]
    }

    fn menu(status: &str, middle: &[TrayItem]) -> Vec<TrayItem> {
        let mut items = vec![label("status", status), TrayItem::Separator];
        items.extend(zooms());
        items.extend_from_slice(middle);
        items.extend(tail());
        items
    }

    #[test]
    fn ready_and_disconnected() {
        assert_eq!(
            menu_items(&ready(), &[]),
            menu("Connected · chrome · 1.5x", &[])
        );
        let gone = Snapshot {
            connection: Connection::Disconnected(DisconnectReason::Refused),
            ..Snapshot::default()
        };
        assert_eq!(
            menu_items(&gone, &[]),
            menu("Waiting for OBS to start", &[])
        );
    }

    #[test]
    fn an_ambiguity_offers_each_capture() {
        let names = vec![InputName("chrome".into()), InputName("terminal".into())];
        let snapshot = Snapshot {
            target: Some(Err(UnresolvedReason::Ambiguous(names))),
            ..ready()
        };
        let expected = menu(
            "Several captures in this scene: chrome, terminal",
            &[
                TrayItem::Separator,
                TrayItem::action("choose:chrome", "Zoom chrome"),
                TrayItem::action("choose:terminal", "Zoom terminal"),
            ],
        );
        assert_eq!(menu_items(&snapshot, &[]), expected);
    }

    #[test]
    fn warnings_are_listed_and_a_refused_chord_is_not_shown() {
        let warning = |key: &str| ConfigWarning {
            key: key.into(),
            detail: "why".into(),
        };
        let snapshot = Snapshot {
            warnings: vec![warning("easeMs")],
            ..ready()
        };
        let items = menu_items(&snapshot, &[warning("keys.zoomIn")]);
        assert_eq!(items[0], label("status", "easeMs: why"));
        assert_eq!(items[2], TrayItem::action("zoomIn", "Zoom in"));
        assert_eq!(items[3], zooms()[1]);
        assert_eq!(
            items[5..8],
            [
                TrayItem::Separator,
                label("warning:0", "⚠ easeMs: why"),
                label("warning:1", "⚠ keys.zoomIn: why"),
            ]
        );
    }

    #[test]
    fn discard_takes_two_clicks_and_only_when_offered() {
        let snapshot = Snapshot {
            discardable: true,
            ..ready()
        };
        let items = menu_items(&snapshot, &[]);
        let sure = TrayItem::action("discard", "Discard it and keep the capture as it is now");
        let submenu = TrayItem::submenu("Discard saved layout…", [sure]);
        assert!(items.contains(&submenu));
        // Not offered: `ready_and_disconnected` compares the whole menu.
        assert_eq!(items.len(), menu_items(&ready(), &[]).len() + 1);
    }

    #[test]
    fn every_pick_means_something() {
        for (id, expected) in [
            ("zoomIn", Command::ZoomIn),
            ("zoomOut", Command::ZoomOut),
            ("reset", Command::Reset),
            ("discard", Command::DiscardSavedLayout),
            ("reload", Command::ReloadConfig),
            ("quit", Command::Quit),
            ("choose:a b", Command::Choose(InputName("a b".into()))),
        ] {
            assert_eq!(command(id), Some(expected), "{id}");
        }
        assert_eq!(command("status"), None);
        assert_eq!(command(EDIT), None);
    }
}
