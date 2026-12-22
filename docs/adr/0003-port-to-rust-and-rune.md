# Port to Rust, with Rune confined to one crate

Lookit should run on Windows and Linux as well as macOS. We are rewriting it in Rust as three crates: `lookit-core` (pure, no dependencies), `lookit` (OBS, journal, config, session, trackers) and `lookit-app` (HUD, tray, hotkeys). Only `lookit-app` may depend on [Rune](https://github.com/anomalyco/rune), pinned to one commit, because Rune has no releases and changes daily. If Rune fails us, only that crate is rewritten.

The findings behind this are in [rune-port.md](../rune-port.md).

## Considered options

**Keep Swift on macOS and write Rust for the other platforms.** The Mac app stays untouched, but the framing, restore and OBS code would exist twice. Avoiding a second codebase was part of the reason for ADR 0001.

**Use a different UI toolkit.** Not evaluated. It stays possible, since nothing below `lookit-app` knows about Rune.

## Consequences

Linux ships without a HUD, with tray and hotkeys only. Nothing there can hide an overlay from capture, and invariant 4 is worth more than the HUD.

Zoom does not work on Wayland, which does not tell an app where the cursor is. Whether X11-only Linux is worth shipping is decided once Windows works.

The Swift app keeps shipping until the Rust app passes the same checks on macOS. `restore.json` keeps its field names, because the first Rust run may have to repair a layout the Swift app left behind.
