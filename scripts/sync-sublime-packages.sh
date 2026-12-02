#!/usr/bin/env bash
# Replace third_party/sublime-packages with another sublimehq/Packages revision.
#
# The tree is vendored, not a submodule: build.rs compiles it into the syntax
# index and packaging copies it into the app bundle. Re-run this to move the
# pin, then update the revision in NOTICE.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
dest="$repo/third_party/sublime-packages"
ref=${1:-}
case "$ref" in
  [0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]*) ;;
  *) echo "usage: $0 <commit>   (full upstream commit id)" >&2; exit 2 ;;
esac
case "$ref" in
  *[!0-9a-f]*) echo "usage: $0 <commit>   (lowercase hex)" >&2; exit 2 ;;
esac

work=$(mktemp -d "${TMPDIR:-/tmp}/sublime-packages.XXXXXX")
trap 'rm -rf "$work"' EXIT
url="https://codeload.github.com/sublimehq/Packages/tar.gz/$ref"
echo "fetching $url"
curl -fsSL --retry 3 -o "$work/upstream.tgz" "$url"
tar -xzf "$work/upstream.tgz" -C "$work"
src="$work/Packages-$ref"
test -f "$src/LICENSE" || { echo "unexpected archive layout" >&2; exit 1; }

# Stage next to the target, then swap, so an interrupted run does not leave a
# half-copied tree behind.
rm -rf "$work/next"
rsync -a --delete "$src/" "$work/next/"
rm -rf "$dest.new"
mv "$work/next" "$dest.new"
rm -rf "$dest"
mv "$dest.new" "$dest"

count=$(find "$dest" -type f | wc -l | tr -d ' ')
echo "third_party/sublime-packages now at $ref ($count files)"
echo "update the revision in NOTICE, then run: cargo test -p vel-syntax --locked"
