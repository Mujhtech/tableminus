#!/bin/bash
# Refresh the checked-in welcome image and ICNS, or compile resources for the app.
set -euo pipefail
cd "$(dirname "$0")/.."

compile_icon() {
    local output
    mkdir -p "$1/Resources"
    output=$(cd "$1" && pwd)
    xcrun actool "$PWD/assets/AppIcon.icon" --compile "$output/Resources" \
        --platform macosx --target-device mac --minimum-deployment-target 13.0 \
        --app-icon AppIcon --standalone-icon-behavior all \
        --output-partial-info-plist "$output/icon.plist" --output-format human-readable-text
}

if [[ $# == 2 && $1 == --compile ]]; then
    compile_icon "$2"
    exit
elif [[ $# != 0 ]]; then
    echo "Usage: $0 [--compile output-directory]" >&2
    exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
compile_icon "$work"
iconutil -c iconset "$work/Resources/AppIcon.icns" -o "$work/AppIcon.iconset"
cp "$work/AppIcon.iconset/icon_512x512@2x.png" assets/icon-1024.png
cp "$work/Resources/AppIcon.icns" assets/AppIcon.icns
