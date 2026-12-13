#!/bin/bash
# Package TableMinus.app as a disk image whose window shows the app, an
# arrow and Applications to drag it to.
#
#   scripts/make-dmg.sh path/to/TableMinus.app path/to/TableMinus.dmg
#
# Signing and notarizing the image are left to the caller
# (scripts/release-mac.sh, or the release workflow).
set -euo pipefail

app=$(cd "$(dirname "${1:?Usage: $0 TableMinus.app OUTPUT.dmg}")" && pwd)/$(basename "$1")
output=$(cd "$(dirname "${2:?Usage: $0 TableMinus.app OUTPUT.dmg}")" && pwd)/$(basename "$2")
cd "$(dirname "$0")/.."
work=target/dmg
venv=target/dmg-venv
mkdir -p "$work"

# dmgbuild writes Finder's layout itself, so no Finder scripting or
# Automation permission is needed. Pinned, and kept out of the repository.
if [[ ! -x $venv/bin/dmgbuild ]]; then
    echo "› Installing dmgbuild"
    python3 -m venv "$venv"
    "$venv/bin/pip" install --quiet --disable-pip-version-check "dmgbuild==1.6.7"
fi

swift scripts/dmg/background.swift "$work"
tiffutil -cathidpicheck "$work/background.png" "$work/background@2x.png" -out "$work/background.tiff" 2> /dev/null

rm -f "$output"
"$venv/bin/dmgbuild" -s scripts/dmg/settings.py -D app="$app" -D background_dir="$work" TableMinus "$output"
