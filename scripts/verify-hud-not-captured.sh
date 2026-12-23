#!/usr/bin/env bash
# Invariant 4: the HUD never appears in the capture.
#
# A blank screenshot on its own proves nothing: the HUD might simply not be
# drawn. So this captures the same screen region twice: once with the HUD made
# capturable on purpose, once normally. The first must show something, the second
# must not, and they must differ.
#
#     ./scripts/verify-hud-not-captured.sh [--rust]
#
# It always builds, so it cannot pass on a stale bundle of the other app. The app
# runs with a temporary home whose config points at a port nothing listens on, so
# it reaches neither your OBS nor your config.

set -euo pipefail
cd "$(dirname "$0")/.."

RUST=()
for arg in "$@"; do
    case "$arg" in
        --rust) RUST=(--rust --release) ;;
        *) echo "unknown argument: $arg" >&2; exit 1 ;;
    esac
done

OUT="${TMPDIR:-/tmp}/lookit-hud-verify"
mkdir -p "$OUT"
BIN="Lookit.app/Contents/MacOS/lookit"
PORT=45599

./scripts/bundle.sh ${RUST[@]+"${RUST[@]}"} >/dev/null

if lsof -nP -iTCP:"$PORT" -sTCP:LISTEN >/dev/null; then
    echo "FAIL: something listens on port $PORT, which must be dead" >&2
    exit 1
fi

FAKE_HOME="$(mktemp -d)"
mkdir -p "$FAKE_HOME/.config/lookit"
cat > "$FAKE_HOME/.config/lookit/config.json" <<JSON
{
  "obs": { "host": "127.0.0.1", "port": $PORT, "password": "" },
  "keys": { "zoomIn": "ctrl+opt+shift+f7", "zoomOut": "ctrl+opt+shift+f8", "reset": "ctrl+opt+shift+f9" }
}
JSON

PID=""
stop() { # only what this script started
    if [[ -n "$PID" ]]; then
        kill "$PID" 2>/dev/null || true
        wait "$PID" 2>/dev/null || true
        PID=""
    fi
}
trap 'stop; rm -rf "$FAKE_HOME"' EXIT

shoot() { # $1 = LOOKIT_HUD_CAPTURABLE value, $2 = output png
    stop
    # CFFIXED_USER_HOME as well: Foundation, so the Swift app, ignores HOME.
    HOME="$FAKE_HOME" CFFIXED_USER_HOME="$FAKE_HOME" LOOKIT_HUD_CAPTURABLE="$1" "./$BIN" &
    PID=$!
    sleep 3

    local frame
    frame="$(swift scripts/hud-frame.swift "$PID")" || { echo "FAIL: no HUD on screen" >&2; exit 1; }
    echo "  HUD at $frame (capturable=$1)"
    screencapture -x -R"$frame" "$2"
}

shoot 1 "$OUT/capturable.png"
shoot 0 "$OUT/excluded.png"
stop

a="$(md5 -q "$OUT/capturable.png")"
b="$(md5 -q "$OUT/excluded.png")"

echo
if [[ "$a" == "$b" ]]; then
    echo "FAIL: the two captures are identical — capture exclusion had no effect,"
    echo "      so the HUD would appear in a display capture."
    exit 1
fi

echo "PASS: the two captures differ. Look at both: the HUD must be in"
echo "      $OUT/capturable.png and absent from"
echo "      $OUT/excluded.png"
