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

# The icon, drawn once and kept in assets/.
if [[ ! -f assets/AppIcon.icns ]]; then
    mkdir -p assets
    iconset=$(mktemp -d)/AppIcon.iconset
    mkdir -p "$iconset"
    swift scripts/make-icon.swift assets/icon-1024.png
    for size in 16 32 128 256 512; do
        sips -z $size $size assets/icon-1024.png --out "$iconset/icon_${size}x${size}.png" >/dev/null
        double=$((size * 2))
        sips -z $double $double assets/icon-1024.png --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
    done
    iconutil -c icns "$iconset" -o assets/AppIcon.icns
fi

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "target/$profile/tableminus" "$app/Contents/MacOS/TableMinus"
cp assets/AppIcon.icns "$app/Contents/Resources/AppIcon.icns"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>TableMinus</string>
    <key>CFBundleDisplayName</key><string>TableMinus</string>
    <key>CFBundleIdentifier</key><string>${BUNDLE_ID:-app.tableminus}</string>
    <key>CFBundleExecutable</key><string>TableMinus</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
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
