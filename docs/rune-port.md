# Porting Lookit to Rust and Rune

Status: accepted in [ADR 0003](./adr/0003-port-to-rust-and-rune.md). Work is tracked in [#1](https://github.com/derangga/lookit/issues/1).
Explored 2026-12-22 against Rune `da9b4341` and OBS 32.1.1.

Vocabulary is in [CONTEXT.md](../CONTEXT.md). The current design is in [DESIGN.md](../DESIGN.md).

## Summary

The port is feasible on macOS, Windows and Linux X11. Linux Wayland needs a separate experiment first.

- **Rune is a UI framework, not a language.** The port is a rewrite from Swift to Rust, with Rune drawing the HUD and handling the tray and hotkeys.
- **Rune covers the shell.** It does not cover the part that makes Lookit work: finding the captured window or display and reading the cursor relative to it. We write that once per platform.
- **Wayland does not tell an app where the cursor is.** The current design cannot run there. There is one plausible way around it, described in [Wayland](#wayland).
- **Rune is pre-release and changes fast.** It received 2,973 commits in the week before this was written, and it has no release. Only one crate should depend on it.
- **The current Swift app has a restore bug** that this work uncovered. It is tracked in [#2](https://github.com/derangga/lookit/issues/2). See [Bug found](#bug-found-in-the-current-app).

### Options

| | Option | Result |
|---|---|---|
| **A** | **Rust core and session, with Rune only in the app crate (Recommended)** | One codebase. If Rune breaks or stalls, only the HUD, tray and hotkeys are rewritten. |
| B | Keep Swift on macOS, write Rust for Windows and Linux | The Mac app stays untouched, but the framing, restore and OBS code exist twice. ADR 0001 rejected a plugin partly to avoid two codebases. |
| C | Rust with a different UI toolkit | Same work as A outside the HUD. Not evaluated here. A keeps this open. |

A is recommended because its riskiest parts already run: a Rune HUD, tray and hotkeys on this Mac, and the restore logic under test. Both are described below.

## Findings

### What was run, and what was only read

| Claim | Evidence |
|---|---|
| HUD, tray, capture exclusion request, and hotkey register and unregister work on macOS | Ran a spike on this Mac |
| The proposed restore and frame-sending code is correct in order | Compiled, 4 tests pass |
| The current app can crop after restoring | Reproduced using the app's own classes |
| Windows and Linux behavior of Rune | Read from source only |
| OBS capture settings on Windows and Linux | Read from OBS 32.1.1 source only |

Nothing had been run on Windows or Linux when this was written. CI now runs the Windows app and tracker on a real desktop, but without OBS and on one display at 100% scaling. The Linux app was run in a container against OBS 30.0.2 on X11, for two monitors and a window, with and without OBS's own crop. There, OBS had no GPU, so its window picture was copied for it.

### What Rune gives us

| Lookit needs | macOS | Windows | Linux X11 | Linux Wayland |
|---|---|---|---|---|
| Tray icon and menu | Yes | Yes | Yes. GNOME needs an extension, which Ubuntu 24.04 ships and turns on | Same as X11 |
| Global hotkeys, changeable at runtime | Yes, no permission prompt | Yes | Yes | Through the desktop portal. The user may be asked, and may pick a different key |
| HUD that never takes focus | Yes | Yes | Yes | Only where the compositor has layer-shell. GNOME does not |
| HUD placed and kept on top | Yes | Yes | Yes | Not on GNOME ([#11497](https://github.com/anomalyco/rune/issues/11497)) |
| HUD hidden from capture | Yes | Windows 10 2004 or newer | **No** | **No** |
| Native pop-up menus (scene and zoom pickers) | Yes | Yes | No, draw our own | No, draw our own |
| Display list with bounds and scale | Yes | Yes | Yes | Yes, but positions are compositor units |
| Packaging | `.app`, `.dmg` | portable, MSIX | `.deb`, AppImage | same |

On Windows versions before 10 2004, the exclusion flag behaves like [`WDA_MONITOR`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowdisplayaffinity), so the HUD would not be cleanly hidden.

### What Rune does not give us

- **No public API for the cursor position.** Rune reads it internally for overlays, but does not expose it.
- **No way to follow a window by id.** Its window list is part of its own screen capture feature, which Lookit does not need.
- **No public WebSocket client.** Use `tokio-tungstenite`.
- **An overlay cannot report where the user dragged it.** Lookit saves the HUD position, so the app must handle the drag itself and set the position, which means it always knows it. This is untested.

### Spike results on this Mac

| | |
|---|---|
| Clean debug build | 59 s |
| Debug binary | 224 MB. Release size and idle memory were not measured |
| HUD capabilities | capture exclusion `Requested`, placement and always-on-top `Supported` |
| Hotkey register, then unregister | both `Ok` |
| Reading the cursor with `CGEventGetLocation` | 10,000 reads in 1.8 ms, already in top-left coordinates |

`Requested` means macOS accepted the request. It does not prove that the HUD is missing from a capture. `verify-hud-not-captured.sh` proved that for the Swift HUD on macOS 15.7.7. This Mac now runs a newer macOS, so repeat the check for both apps.

### How risky Rune is

- No releases, no tags to pin. The supported way to depend on it is a git commit.
- All 50 commits in a shallow clone were made on the same day.
- The project does not accept pull requests. We can only open issues, or keep a patched copy.
- It is MIT licensed, and its Linux and Windows tests run every two hours when there are new commits.

Pin one commit. Upgrade on purpose, not on a schedule.

### How OBS describes a capture on each platform

This is the largest difference between platforms. macOS is what Lookit handles today.

| Platform | Input kind | What identifies the source | Consequence |
|---|---|---|---|
| macOS | `screen_capture` | window id or display UUID | Works today |
| Windows | `monitor_capture` | `monitor_id`, a device interface name | Match it with `EnumDisplayDevices` |
| Windows | `window_capture` | `window` = `title:class:exe`, plus `priority` | **No window id.** We must repeat OBS's matching rules |
| Windows | `game_capture` | varies by mode | Leave unsupported at first |
| X11 | `xshm_input`, `xshm_input_v2` | `screen`, an index | Has its own `cut_*` crop, which shifts the origin |
| X11 | `xcomposite_input` | `capture_window` = id, name and class | Try the id, then name and class, as OBS does |
| Wayland | `pipewire-*-capture-source` | `RestoreToken` only | **Cannot tell what is captured** |

Three details will cause wrong framing if missed:

1. **`captureKinds` lists none of the X11 or Wayland kinds, nor `monitor_capture`.** Until it does, Lookit would report that the scene has no capture. Cameras stay excluded because they are never added.
2. **Windows window capture defaults to the client area**, without the title bar and borders. With `client_area` off, the rectangle is the extended frame bounds, not `GetWindowRect`.
3. **OBS defaults are omitted from settings.** A missing `client_area` means `true`. This is the same trap as the missing `type` on macOS.

`matchesSource`, which compares the rectangle with the size OBS reports, stays as the safety check on every platform. On Windows and X11, coordinates are physical pixels, so `scale` is 1. The process must be per-monitor DPI aware.

### Wayland

By design, a Wayland app only learns the cursor position [inside its own windows](https://wiki.libsdl.org/SDL3/README-wayland/raw). An OBS plugin with the same purpose [has the same problem](https://obsproject.com/forum/threads/zoominator-wayland-mouse-follow-broken-requesting-xdg-desktop-portal-support.196184/).

A possible route is for Lookit to open its own [ScreenCast portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.impl.portal.ScreenCast.html) session in `Metadata` cursor mode. The compositor then sends the cursor position with the stream. OBS draws that position directly onto the frame, so it is already in source pixels. Lookit would not need to know where the window is.

The costs:

- The user picks the same window or display twice, once in OBS and once in Lookit. Lookit can only compare sizes to check that they match.
- The desktop shows that a second app is recording.
- Lookit needs a PipeWire client. Rune's own screen capture does not expose cursor metadata.
- Support varies. [One project reports](https://github.com/getopenscreen/openscreen/pull/157) that Hyprland's portal lacks this mode.

Until that is proven, Lookit on Wayland should say that zoom is unsupported and do nothing else.

### Invariants on each platform

| Invariant | Effect of the port |
|---|---|
| 1. No journal, no zoom | Kept, and now enforced by a type |
| 2. At most one dirty scene item | Kept. One task owns all state |
| 3. The camera is never zoomed | Kept. Still chosen by input kind |
| 4. The HUD never appears in the capture | **Cannot be met on Linux with a HUD.** See below |
| 5. The pure core imports nothing | Kept. `lookit-core` has no dependencies |
| 6. Never crash on hot-reload | Kept |

**For invariant 4, ship Linux without a HUD.** The tray and hotkeys do the same work. Hiding the HUD only when a display is captured leaves a gap: Lookit hears about a scene switch after it happens, so the HUD could appear in a recording for a few frames.

On Windows, create the HUD hidden and show it only if Rune reports `Requested`. Also check that Windows is version 2004 or newer.

### Bug found in the current app

`DirtyScope.release` writes the pristine transform to OBS directly, going around `TransformSender`. `TransformSender.reset()` clears `lastPosted` but not `pending`. If a frame is waiting when the release starts, it is sent after the restore.

Reproduced with the app's own classes and a 50 ms round trip:

```
frame crop=200.0
RESTORE crop=0.0
frame crop=250.0
journal still on disk: false
```

The scene item stays cropped, and the journal that could repair it is gone. That defeats invariant 1.

It should be rare. A frame only waits when a round trip takes longer than a 33 ms tick, and the slowest measured was 7.41 ms. An OBS stall during a scene switch could trigger it. The fix is to drop the pending frame and wait for the one in flight before restoring.

## Technical design

This follows the order in [CLAUDE.md](../CLAUDE.md): shapes, A, cardinality, E, R, boundary, behavior, scope, swap R.

### Layout

```
crates/
  lookit-core/   shapes, zoom, pan, ease, pick, map      no dependencies
  lookit/        OBS, journal, config, session, trackers  no Rune
  lookit-app/    HUD, tray, hotkeys                       the only crate that uses Rune
```

`lookit-core` ports almost line for line. Swift `rounded()` and Rust `f64::round` both round halves away from zero, so crops stay identical. Cargo stops the core from gaining dependencies, but it cannot stop it using `std::fs` or `std::net`. That part stays a review rule.

### §1 Shapes

Most shapes carry over unchanged. These are new or different:

```rust
/// What OBS says is captured, after parsing.
enum CaptureSource {
    MacWindow(WindowId),
    MacDisplay(DisplayUuid),
    WinMonitor(MonitorId),
    WinWindow { title: String, class: String, exe: String, priority: WindowPriority, area: WindowArea },
    X11Screen { index: u32, cut: CropInsets },
    X11Window { id: u32, name: String, class: String, cut: CropInsets },
}

/// Where the cursor is, in the only terms the tick loop needs.
enum Pointer { Inside(SourcePoint), Outside }   // Outside = Frozen

/// The source vanished, or its id now belongs to another app.
struct SourceGone;
```

Errors:

```
ObsError     = ServerDisabled | Refused | AuthFailed | RequestFailed(code, comment) | Dropped | TimedOut
TargetError  = NoCaptureInScene | Ambiguous([InputName]) | SourceNotFound
             | UnsupportedCapture(kind) | UnsupportedSession(Wayland)
JournalError = WriteFailed | Corrupt | DeleteFailed | StillHeld(InputName)
RestoreError = Obs(ObsError) | Journal(JournalError)
```

`TimedOut` is new. Today, a request that OBS never answers waits until the socket drops.

### The main change: one tracker instead of cursor plus locator

Today the tick reads the cursor, locates the source, then maps one onto the other. That assumes a global cursor exists. The port asks a single question instead: where is the cursor inside this source?

```rust
trait Tracker {
    type Bound;   // window id and owner, HWND and process id, X11 window, ...

    /// Find the source, and prove it is the size OBS reports.
    fn bind(&self, source: &CaptureSource, size: SourceSize) -> Result<Self::Bound, TargetError>;

    /// Called every tick.
    fn sample(&self, bound: &Self::Bound) -> Result<Pointer, SourceGone>;
}
```

On macOS, Windows and X11, `sample` reads the cursor, locates the source and calls the pure `map_cursor`. On Wayland it would return the portal's position. The tick loop is the same everywhere.

### §2 A: the happy path

**Startup**

```ts
main
  → loadConfig
  → startSession                     // own thread, owns all state
  → registerHotkeys
  → showTray
  → showHud                          // macOS and Windows only

session
  → obs.connect
    → websocket.open
    → identify
  → restoreJournalIfPresent
    → readJournal                    // boundary
    → obs.setSceneItemTransform      // pristine
    → deleteJournal
  → readScenes
  → resolveTarget
    → obs.getCurrentProgramScene
    → obs.getSceneItemList
    → pickCaptureItem                // pure
    → obs.getInputSettings
    → captureSource                  // boundary, per input kind
    → obs.getSceneItemTransform
    → tracker.bind
  → publish(Snapshot)                // what the HUD and tray draw
```

**Tick**

```ts
tick
  → tracker.sample
  → ease                             // pure
  → nextPanCenter                    // pure
  → zoomCrop                         // pure
  → frames.post                      // never waits
```

**Hotkey**

```ts
command ▸ zoomIn
  → nextStop                         // pure
  → Held.acquire                     // journal first, then a FrameSender exists
  → aim
```

**Scene switch**

```ts
obs.events ▸ CurrentProgramSceneChanged
  → Held.release
    → frames.finish                  // nothing of ours left on the wire
    → obs.setSceneItemTransform      // pristine, always the last write
    → deleteJournal
  → readScenes
  → resolveTarget
```

### §3 Cardinality

```
Stream:  obs.events · tick(30Hz, only while dirty) · commands · configFileChanges
         snapshots → UI · previewFeed(2Hz, 8Hz after a reframe)
Effect:  connect · each request · bind · journal read/write · release
Latest:  frames → OBS (one value, newest wins)
```

The session is one task that takes one thing at a time:

```rust
loop {
    tokio::select! {
        Some(command) = commands.recv()       => session.command(command).await,
        Some(event)   = events.recv()         => session.obs_event(event).await,
        _ = ticks.tick(), if session.dirty()  => session.tick(),
    }
}
```

It runs on its own thread with a current-thread Tokio runtime. Rune's thread only draws the latest `Snapshot` and sends `Command`s. The Swift app starts several main-actor tasks that can interleave at each `await`. Here a release always finishes before the next command starts.

The socket needs its own task, so that a request can be answered while the session waits for it. Set `ticks` to skip missed ticks rather than catch up.

### §4 E: where it breaks

```ts
loadConfig
  ⚠ unreadable    → escape: write defaults, continue
  ⚠ malformed     → escape: keep last-good, warn
  ⚠ badKeybinding → escape: skip that binding, warn
obs.connect
  ⚠ refused        → RETRY backoff
  ⚠ serverDisabled → RETRY slowly, say how to enable it
  ⚠ authFailed     → escape: stop, say why
any obs request
  ⚠ timedOut → escape: treat as dropped, reconnect
  ⚠ dropped  → RETRY connect; the journal covers the dirty item
resolveTarget
  ⚠ noCaptureInScene   → escape: unresolved, hotkeys do nothing
  ⚠ ambiguous          → escape: tray picker, remember
  ⚠ sourceNotFound     → escape: unresolved
  ⚠ unsupportedCapture → escape: unresolved, name the kind
  ⚠ unsupportedSession → escape: unresolved, "zoom needs X11"
tick
  ⚠ Outside     → not an error: Frozen
  ⚠ SourceGone  → escape: release, then re-resolve
  ⚠ frame failed → escape: send the next frame even if identical
  ⚠ empty source → DIE                              // the only one
Held.acquire
  ⚠ writeFailed → escape: REFUSE TO ZOOM
Held.release
  ⚠ obs or journal → escape: stay dirty, keep the journal
registerHotkeys
  ⚠ conflict | permissionDenied → escape: warn, the tray still works
showTray
  ⚠ no tray host (GNOME) → escape: hotkeys still work, log it
showHud
  ⚠ exclusion not Requested → escape: no HUD           // invariant 4
```

### §5 R: what each node needs

```
zoomCrop, nextPanCenter, ease, pickCaptureItem, mapCursor   R = never
tracker.*                                                   R = Tracker
every obs.*                                                 R = Obs
journal *                                                   R = Journal
loadConfig / watch                                          R = ConfigStore
tick                                                        R = Tokio clock (pausable in tests)
HUD, tray, hotkeys                                          R = Rune, and only commands and snapshots
```

Traits carry R in Rust, passed as parameters like the closures in the Swift version.

### §6 Boundary

```
obs-websocket JSON      → Transform, SceneItemList, SceneList, ObsEvent
input settings per kind → CaptureSource
config.json             → Config
restore.json            → Pristine
OS window and display lists → Tracker::Bound
```

`restore.json` must keep its current field names. The first run of the Rust app may have to restore a layout that the Swift app left behind.

On macOS, keep `~/.config/lookit`. Use `%APPDATA%\lookit` on Windows and `$XDG_CONFIG_HOME/lookit` on Linux.

### §7 Behavior

```
reconnect + backoff  ⟳ obs.connect
timeout              ⟳ every obs request
coalesce + dedupe    ⟳ frames.post        // tokio watch channel
lastGood             ⟳ loadConfig
log                  ⟳ all
```

### §8 Scope

The dirty scene item is a value that owns the only way to send frames. This code compiles and is tested, with the transform reduced to one field:

```rust
/// The only way to hold a `FrameSender` is to have written the journal first.
pub struct Held { pub pristine: Pristine, pub frames: FrameSender }

impl Held {
    pub fn acquire(pristine: Pristine, journal: &impl Journal, obs: Arc<impl Obs>)
        -> Result<Self, JournalError>
    {
        journal.write(&pristine)?;
        Ok(Self { pristine, frames: FrameSender::spawn(obs) })
    }

    /// Consumes the sender, so no frame can follow the restore.
    pub async fn release(self, journal: &impl Journal, obs: &impl Obs)
        -> Result<(), (Pristine, RestoreError)>
    {
        self.frames.finish().await;
        let restore = Frame { crop_left: self.pristine.crop_left };
        obs.set_transform(restore).await
            .map_err(|e| (self.pristine.clone(), RestoreError::Obs(e)))?;
        journal.delete().map_err(|e| (self.pristine, RestoreError::Journal(e)))
    }
}
```

`FrameSender` wraps `tokio::sync::watch`, a channel that holds one value and replaces it with the newest:

```rust
pub fn post(&self, frame: Frame) {
    let resend = self.failed.swap(false, Ordering::Relaxed);
    self.tx.send_if_modified(|last| {
        let send = resend || last.as_ref() != Some(&frame);
        if send { *last = Some(frame); }
        send
    });
}

async fn finish(self) { drop(self.tx); let _ = self.task.await; }
```

This gives two guarantees the Swift version has to maintain by hand:

- **No journal, no zoom.** Without a journal write there is no `FrameSender`, so there is nothing to send with.
- **The restore is the last write.** `release` consumes the sender. The bug above cannot be written.

`release` hands back the pristine transform on failure, and the session stays dirty with it. The request timeout matters here: without it, `finish` could wait forever.

Rust has no async `Drop`, so a crash or force quit still depends on the journal, as it does today. The journal write should flush to disk before the rename. The current atomic write does not explicitly do so.

### §9 Swap R

```ts
// Production
tick
  → Tracker.mac | win | x11          → OS cursor and window calls
  → Clock                            → 30Hz interval
  → Obs.live                         → tokio-tungstenite

// Tests
tick
  → Tracker.scripted                 → [Inside(0,0), Inside(900,400), Outside]
  → Clock                            → paused, advanced by hand
  → Obs.recording                    → captures transforms
```

The four tests already written cover: restore is the last write, coalescing and dedupe, a failed restore keeps the journal, and no journal means no zoom.

For the port itself, `lookit-check` is the specification. It has 1,902 lines of assertions. Port each section with the module it covers. Rust's built-in `#[test]` is enough.

### Hotkey defaults

Existing macOS configs keep working. Rune parses the defaults `cmd+opt+=`, `cmd+opt+-` and `cmd+opt+0` (tested). It rejects `cmd+opt++` and `cmd+opt+_`, which Lookit accepts today, so map `+` to `=` and `_` to `-` first.

On Windows and Linux, use `ctrl+alt+shift` with `=`, `-` and `0`. Avoid plain `ctrl+alt`: Windows treats it as AltGr, so on a German keyboard `ctrl+alt+0` would block typing `}`.

## Plan

Each step ends with something that can be checked. Stop at a gate that fails.

| Step | Work | Gate |
|---|---|---|
| Separate | Fix the restore bug in Swift ([#2](https://github.com/derangga/lookit/issues/2)) | The reproduction above ends with the restore |
| 1 | `lookit-core` in Rust, with its checks | Same results as the Swift checks |
| 2 | `lookit`: OBS, journal, config, session, macOS tracker. No UI | Zooms real OBS from a terminal. Killing it mid-zoom restores on the next run |
| 3 | `lookit-app` on macOS | HUD is absent from a real capture. Dragging it saves its position. Clicking it does not take focus. Idle memory is acceptable |
| 4 | Windows tracker and packaging | Correct framing for a monitor, a window with and without client area, and two displays with different scaling |
| 5 | X11 tracker, tray and hotkeys, no HUD | Correct framing for a display and a window |
| 6 | Wayland experiment | Cursor metadata matches OBS's pixels on GNOME and KDE |

Steps 1 and 2 do not involve Rune. If step 3 fails, they still stand, and option C is open.

Keep shipping the Swift app until step 3 passes. Do not run both apps at once: each would keep its own record of the same scene item.

Steps 4 to 6 need real Windows and Linux machines with OBS.

## Decisions

1. **Linux ships without a HUD.** Invariant 4 is not weakened.
2. **X11-only Linux is decided after step 4.** Many current Linux desktops start in Wayland, including recent Ubuntu.
3. **Rune's instability is accepted behind one crate**, with a pinned commit.

## Not checked

- Windows with a real OBS, and with displays of different scaling. Linux on a real machine.
- Whether the Rune HUD is really absent from a capture.
- Dragging an overlay and saving its position.
- Release binary size, idle memory and CPU use.
- Showing the live preview in a Rune HUD. Rune decodes JPEG and has an updatable image type, but this was not tried.
- Which GNOME versions support hotkeys through the portal. Sources disagreed.

## Sources

- [Rune](https://github.com/anomalyco/rune) at `da9b4341`: `crates/rune/README.md`, `ELECTRON.md`, `crates/rune-host/src/overlay`, `crates/rune-shell/src/shortcuts/README.md`
- [OBS 32.1.1](https://github.com/obsproject/obs-studio/tree/32.1.1/plugins): `win-capture`, `linux-capture`, `linux-pipewire`, `libobs/util/windows/window-helpers.c`, `libobs-winrt/winrt-capture.cpp`
- [Tungstenite](https://github.com/snapview/tungstenite-rs)
- Pages linked in the text
