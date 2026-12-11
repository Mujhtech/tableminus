#!/bin/bash
# Build TableMinus.app (in dist/) with its icon, and sign it.
#
#   scripts/bundle.sh                 release build, ad-hoc signature
#   scripts/bundle.sh --debug         reuse the debug build (faster)
#   CODESIGN_IDENTITY="Developer ID Application: …" scripts/bundle.sh
#                                     sign for distribution (hardened runtime)
#   NOTARY_PROFILE=name …             also notarize and staple, with a
#                                     profile from `xcrun notarytool store-credentials`
set -euo pipefail
cd "$(dirname "$0")/.."

profile=release
[[ "${1:-}" == "--debug" ]] && profile=debug
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
app=dist/TableMinus.app

if [[ $profile == release ]]; then
    cargo build --release -p tableminus
else
    cargo build -p tableminus
fi

# Compile the layered icon with a supporting Xcode, or use the static export.
icon_build=$(mktemp -d)
trap 'rm -rf "$icon_build"' EXIT
xcode_major=$(xcodebuild -version 2>/dev/null | sed -n 's/^Xcode \([0-9][0-9]*\).*/\1/p') || xcode_major=0
if (( xcode_major >= 26 )); then
    scripts/make-icon.sh --compile "$icon_build"
else
    mkdir "$icon_build/Resources"
    cp assets/AppIcon.icns "$icon_build/Resources/AppIcon.icns"
fi

rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
cp "target/$profile/tableminus" "$app/Contents/MacOS/TableMinus"
cp -R "$icon_build/Resources" "$app/Contents/Resources"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>TableMinus</string>
    <key>CFBundleDisplayName</key><string>TableMinus</string>
    <key>CFBundleIdentifier</key><string>${BUNDLE_ID:-app.tableminus}</string>
    <key>CFBundleExecutable</key><string>TableMinus</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
PLIST
if [[ -f "$icon_build/icon.plist" ]]; then
    /usr/libexec/PlistBuddy -c "Merge \"$icon_build/icon.plist\"" "$app/Contents/Info.plist"
else
    plutil -insert CFBundleIconFile -string AppIcon "$app/Contents/Info.plist"
fi

identity="${CODESIGN_IDENTITY:--}"
if [[ "$identity" == "-" ]]; then
    # Ad hoc: runs on this Mac; others must allow it in System Settings.
    codesign --force --sign - "$app"
else
    # Hardened runtime; Oracle's Instant Client is loaded at run time and
    # isn't signed by us, so library validation is relaxed.
    entitlements=$(mktemp)
    cat > "$entitlements" <<ENT
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
    <key>com.apple.security.cs.disable-library-validation</key><true/>
</dict></plist>
ENT
    codesign --force --options runtime --timestamp --entitlements "$entitlements" --sign "$identity" "$app"
fi
codesign --verify --strict --verbose=1 "$app"

if [[ -n "${NOTARY_PROFILE:-}" ]]; then
    zip=dist/TableMinus-$version.zip
    ditto -c -k --keepParent "$app" "$zip"
    xcrun notarytool submit "$zip" --keychain-profile "$NOTARY_PROFILE" --wait
    xcrun stapler staple "$app"
    ditto -c -k --keepParent "$app" "$zip"
    echo "Notarized: $zip"
fi
echo "Built $app ($profile, version $version)"
