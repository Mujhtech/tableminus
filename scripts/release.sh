#!/bin/bash
# Make a release: set the version in Cargo.toml, commit it, and tag it.
# Then scripts/release-mac.sh builds, notarizes and publishes it from this
# Mac; or pushing the tag runs .github/workflows/release.yml, which builds
# the app on GitHub for Apple Silicon and Intel and publishes it.
#
#   scripts/release.sh 0.2.0        then: scripts/release-mac.sh
#                                   or:   git push origin main v0.2.0
set -euo pipefail
cd "$(dirname "$0")/.."

version=${1:-}
if [[ ! $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]]; then
    echo "Usage: $0 VERSION   (like 0.2.0)" >&2
    exit 1
fi
tag="v$version"
if [[ $(git branch --show-current) != main ]]; then
    echo "Releases are made from main." >&2
    exit 1
fi
if [[ -n $(git status --porcelain) ]]; then
    echo "Commit or stash the changes first." >&2
    exit 1
fi
if git rev-parse -q --verify "refs/tags/$tag" > /dev/null; then
    echo "$tag is already tagged." >&2
    exit 1
fi

# The workspace's version is the first in Cargo.toml; bundle.sh reads it
# from there too.
current=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
if [[ $version != "$current" ]]; then
    awk -v v="$version" '!done && /^version = "/ { sub(/"[^"]*"/, "\"" v "\""); done = 1 } 1' Cargo.toml > Cargo.toml.new
    mv Cargo.toml.new Cargo.toml
    # Cargo.lock lists the workspace's crates at their version.
    cargo update --workspace --quiet
    git commit --quiet -m "chore: release $version" Cargo.toml Cargo.lock
    echo "Set the version to $version (was $current)."
fi
git tag -a "$tag" -m "TableMinus $version"
echo "Tagged $tag. To build and publish it:"
echo "  scripts/release-mac.sh          on this Mac, signed and notarized"
echo "  git push origin main $tag   or on GitHub"
