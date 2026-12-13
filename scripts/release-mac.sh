#!/bin/bash
# Build, sign and notarize a release on this Mac, for Apple Silicon and
# Intel, and publish it on GitHub: what .github/workflows/release.yml does,
# without the signing certificate or notary credentials leaving this Mac.
#
#   scripts/release.sh 0.2.0        sets the version, commits, tags v0.2.0
#   scripts/release-mac.sh          builds, notarizes and publishes v0.2.0
#
# Needs: a Developer ID Application certificate in the keychain; a notarytool
# profile (NOTARY_PROFILE, default "tableminus-notary"), made once with
#   xcrun notarytool store-credentials tableminus-notary --apple-id <you> --team-id <team>
# the Rust target for the other kind of Mac (rustup target add
# x86_64-apple-darwin on Apple Silicon); and gh signed in.
#
# The workflow still runs when the tag is pushed, but the release already
# has its builds by then, so it builds nothing.
set -euo pipefail
cd "$(dirname "$0")/.."

die() {
    echo "$*" >&2
    exit 1
}

profile=${NOTARY_PROFILE:-tableminus-notary}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
tag=v$version
out=dist/release-$version

case $(uname -m) in
    arm64) here=apple-silicon there=intel target=x86_64-apple-darwin ;;
    x86_64) here=intel there=apple-silicon target=aarch64-apple-darwin ;;
    *) die "Releases are built on a Mac." ;;
esac

echo "› Checking"
[[ $(git branch --show-current) == main ]] || die "Releases are made from main."
[[ -z $(git status --porcelain --untracked-files=no) ]] || die "Commit or stash the changes first."
git rev-parse -q --verify "refs/tags/$tag" > /dev/null || die "Tag it first: scripts/release.sh $version"
[[ $(git rev-parse "$tag^{commit}") == $(git rev-parse HEAD) ]] || die "$tag isn't the commit checked out."
repo=$(gh repo view --json nameWithOwner --jq .nameWithOwner)
[[ -z $(git ls-remote --tags origin "refs/tags/$tag") ]] || die "$tag is already on GitHub."
! gh release view "$tag" > /dev/null 2>&1 || die "$tag already has a release on GitHub."
identity=$(security find-identity -v -p codesigning | sed -n 's/.*"\(Developer ID Application: .*\)"$/\1/p' | head -1)
[[ -n $identity ]] || die "No Developer ID Application certificate in the keychain."
xcrun notarytool history --keychain-profile "$profile" > /dev/null ||
    die "No notarytool profile \"$profile\". Make one with xcrun notarytool store-credentials, or set NOTARY_PROFILE."
rustup target list --installed | grep -qx "$target" || die "Add the Rust target first: rustup target add $target"

rm -rf "$out"
mkdir -p "$out/$here" "$out/$there"

echo "› Building for this Mac ($here)"
# Signed only: each app is notarized below, so bundle.sh mustn't too.
NOTARY_PROFILE= CODESIGN_IDENTITY=$identity scripts/bundle.sh
ditto dist/TableMinus.app "$out/$here/TableMinus.app"

echo "› Building for $there"
cargo build --release -p tableminus --target "$target"
# The same bundle with the other binary, signed as bundle.sh signed this one.
ditto dist/TableMinus.app "$out/$there/TableMinus.app"
cp "target/$target/release/tableminus" "$out/$there/TableMinus.app/Contents/MacOS/TableMinus"
codesign -d --entitlements - --xml dist/TableMinus.app > "$out/entitlements.plist"
codesign --force --options runtime --timestamp --entitlements "$out/entitlements.plist" \
    --sign "$identity" "$out/$there/TableMinus.app"

notarize() {
    local result=$out/notary.json id
    xcrun notarytool submit "$1" --keychain-profile "$profile" --wait --timeout 1h \
        --output-format json > "$result" || true
    if [[ $(jq -r '.status // empty' "$result") != Accepted ]]; then
        cat "$result" >&2
        id=$(jq -r '.id // empty' "$result")
        [[ -z $id ]] || xcrun notarytool log "$id" --keychain-profile "$profile" >&2 || true
        die "Apple didn't notarize $1."
    fi
}

for arch in "$here" "$there"; do
    app=$out/$arch/TableMinus.app
    name=TableMinus-$version-$arch
    expected=$([[ $arch == intel ]] && echo x86_64 || echo arm64)
    [[ $(lipo -archs "$app/Contents/MacOS/TableMinus") == "$expected" ]] || die "$app isn't built for $expected."
    codesign --verify --deep --strict "$app"

    echo "› Notarizing the app ($arch)"
    ditto -c -k --keepParent "$app" "$out/$arch/submit.zip"
    notarize "$out/$arch/submit.zip"
    xcrun stapler staple "$app"
    ditto -c -k --keepParent "$app" "$out/$name.zip"

    echo "› Making and notarizing the disk image ($arch)"
    # The app, and Applications to drag it to.
    mkdir "$out/$arch/dmg"
    ditto "$app" "$out/$arch/dmg/TableMinus.app"
    ln -s /Applications "$out/$arch/dmg/Applications"
    hdiutil create -quiet -volname TableMinus -srcfolder "$out/$arch/dmg" -format UDZO -ov "$out/$name.dmg"
    codesign --force --timestamp --sign "$identity" "$out/$name.dmg"
    notarize "$out/$name.dmg"
    xcrun stapler staple "$out/$name.dmg"

    spctl --assess --type execute "$app"
    xcrun stapler validate -q "$out/$name.dmg"
done

(cd "$out" && shasum -a 256 TableMinus-* > SHA256SUMS.txt && cat SHA256SUMS.txt)
scripts/release-notes.sh "$tag" "$repo" notarized > "$out/notes.md"

echo "› Publishing $tag"
git push origin main
# A draft with every build first, so the workflow the tag starts finds them.
gh release create "$tag" --draft --target "$(git rev-parse HEAD)" --title "TableMinus $version" \
    --notes-file "$out/notes.md" "$out"/TableMinus-* "$out/SHA256SUMS.txt"
git push origin "$tag"
gh release edit "$tag" --draft=false --latest
echo "Published https://github.com/$repo/releases/tag/$tag"
