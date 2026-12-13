#!/bin/bash
# Print the notes for a release: the features, fixes and performance work
# since the last release (from conventional commits), what to download, and,
# for a build Apple hasn't notarized, how to open it. Used by
# .github/workflows/release.yml and scripts/release-mac.sh.
#
#   scripts/release-notes.sh v0.2.0 Mujhtech/tableminus [notarized] > notes.md
set -euo pipefail
cd "$(dirname "$0")/.."

tag=${1:?Usage: $0 TAG OWNER/REPO [notarized]}
repo=${2:?Usage: $0 TAG OWNER/REPO [notarized]}
notarized=${3:-}
version=${tag#v}

previous=$(git describe --tags --abbrev=0 --match 'v*' "$tag^" 2>/dev/null || true)
if [ -z "$previous" ]; then
  echo "The first release of TableMinus. See [what it does](https://github.com/$repo/blob/$tag/docs/features.md)."
  echo
else
  # Conventional commits since the last release, by kind.
  for kind in "feat:Features" "fix:Fixes" "perf:Performance"; do
    type=${kind%%:*}
    lines=$(git log --reverse --format=%s "$previous..$tag" | sed -nE \
      -e "s/^$type\(([^)]+)\)!?: (.*)/- **\1:** \2/p" \
      -e "s/^$type!?: (.*)/- \1/p")
    if [ -n "$lines" ]; then
      printf '## %s\n\n%s\n\n' "${kind#*:}" "$lines"
    fi
  done
fi
echo "## Download"
echo
echo "- Apple Silicon: \`TableMinus-$version-apple-silicon.dmg\`"
echo "- Intel: \`TableMinus-$version-intel.dmg\`"
echo
echo "Each also comes as a \`.zip\` of the app. \`SHA256SUMS.txt\` has their checksums."
if [ "$notarized" != notarized ]; then
  echo
  echo "## Opening it"
  echo
  echo "This build isn't notarized by Apple, so macOS stops it the first time it opens."
  echo "Then open System Settings → Privacy & Security and click **Open Anyway**, or run:"
  echo
  echo '```sh'
  echo "xattr -dr com.apple.quarantine /Applications/TableMinus.app"
  echo '```'
fi
if [ -n "$previous" ]; then
  echo
  echo "**Full changelog:** https://github.com/$repo/compare/$previous...$tag"
fi
