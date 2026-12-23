#!/usr/bin/env bash
# Wrap the lookit binary into a real .app. --rust bundles the Rust port instead
# of the Swift app.
#
# Neither SPM nor cargo can produce a bundle, and Lookit needs one: LSUIElement lives in an
# Info.plist, Login Items only accepts apps, and a stable bundle identity is what
# any future permission grant would attach to.
#
#     ./scripts/bundle.sh [--release] [--rust]

set -euo pipefail

cd "$(dirname "$0")/.."

CONFIGURATION="debug"
RUST=""
for arg in "$@"; do
    case "$arg" in
        --release) CONFIGURATION="release" ;;
        --rust) RUST=1 ;;
        *) echo "unknown argument: $arg" >&2; exit 1 ;;
    esac
done

echo "building ($CONFIGURATION)…"
if [[ -n "$RUST" ]]; then
    PROFILE=()
    [[ "$CONFIGURATION" == "release" ]] && PROFILE=(--release)
    # Rune needs a newer toolchain than a system cargo may be: use the devshell's.
    # 14.0, not the Swift app's 13.0: the devshell's Rust std is built for it.
    # Set inside the devshell so the plist below and the binary cannot drift.
    RUST_MINOS="14.0"
    nix develop -c env MACOSX_DEPLOYMENT_TARGET="$RUST_MINOS" \
        cargo build -p lookit-app ${PROFILE[@]+"${PROFILE[@]}"}
    BIN="${CARGO_TARGET_DIR:-target}/$CONFIGURATION/lookit-app"
else
    swift build -c "$CONFIGURATION" --product lookit
    BIN="$(swift build -c "$CONFIGURATION" --show-bin-path)/lookit"
fi

[[ -x "$BIN" ]] || { echo "no binary at $BIN" >&2; exit 1; }

APP="Lookit.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"

cp "$BIN" "$APP/Contents/MacOS/lookit"

# The devshell links nix's libiconv, which exists only where nix does. macOS
# ships its own. Before signing, which the rewrite would invalidate.
if [[ -n "$RUST" ]]; then
    EXE="$APP/Contents/MacOS/lookit"
    for lib in $(otool -L "$EXE" | awk '/\/nix\/store\/.*libiconv/ {print $1}'); do
        install_name_tool -change "$lib" /usr/lib/libiconv.2.dylib "$EXE"
    done
    if otool -L "$EXE" | tail -n +2 | grep /nix/store >&2; then
        echo "the binary still links /nix/store" >&2
        exit 1
    fi
fi

cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>              <string>Lookit</string>
    <key>CFBundleDisplayName</key>       <string>Lookit</string>
    <key>CFBundleExecutable</key>        <string>lookit</string>
    <key>CFBundleIdentifier</key>        <string>dev.lookit.app</string>
    <key>CFBundlePackageType</key>       <string>APPL</string>
    <key>CFBundleShortVersionString</key><string>0.1.0</string>
    <key>CFBundleVersion</key>           <string>1</string>
    <key>LSMinimumSystemVersion</key>    <string>13.0</string>
    <key>CFBundleIconFile</key>          <string>AppIcon</string>
    <!-- Menubar only: no Dock icon, no app menu. -->
    <key>LSUIElement</key>               <true/>
</dict>
</plist>
PLIST
if [[ -n "$RUST" ]]; then
    plutil -replace LSMinimumSystemVersion -string "$RUST_MINOS" "$APP/Contents/Info.plist"
    VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml)"
    plutil -replace CFBundleShortVersionString -string "$VERSION" "$APP/Contents/Info.plist"
fi

# The icon. CFBundleIconFile and a plain .icns, not CFBundleIconName — the
# latter wants a compiled asset catalog, which an SPM build has no way to make.
#
# LSUIElement means this never reaches the Dock; it is what Finder and Login
# Items show. The menubar image is a template set in code, deliberately: a
# template image inverts with the menubar and a colour icon would not.
ICONSET="Resources/AppIcon.iconset"
if [[ -d "$ICONSET" ]]; then
    mkdir -p "$APP/Contents/Resources"
    iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/AppIcon.icns"
else
    echo "warning: no $ICONSET, building without an icon" >&2
fi

# Ad-hoc signature. Runs last, after the icon: signing a bundle and then adding
# resources to it invalidates the signature. Not for distribution — it stops macOS treating each rebuild
# as a brand new app, which would otherwise reset anything keyed to identity.
if [[ -n "$RUST" ]]; then
    # Fatal: rewriting libiconv broke the linker's signature, and arm64 macOS
    # kills such a binary.
    codesign --force --sign - "$APP"
else
    codesign --force --sign - "$APP" 2>/dev/null || echo "warning: ad-hoc signing failed" >&2
fi

echo "built $APP"
echo "  open $APP                  # run it"
echo "  System Settings > General > Login Items to start it automatically"
