#!/bin/sh
# Stage the exact public upstream zipapp from the reviewed release pin.
set -eu
dest=${1:?directory for the Vapor executables}
name=vapor-trail-0.1.1.pyz
script_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
expected=$(cat "$script_dir/trail-release.sha256")
mkdir -p "$dest"
stage=$(mktemp "$dest/.trail-stage.XXXXXX")
trap 'rm -f "$stage"' EXIT
curl -fsSL --retry 3 "https://github.com/vaportown/vapor-trail/releases/download/v0.1.1/vapor-trail.pyz" -o "$stage"
actual=$(shasum -a 256 "$stage" | awk '{print $1}')
[ "$actual" = "$expected" ] || { echo "Vapor Trail checksum mismatch" >&2; exit 1; }
chmod 644 "$stage"
mv -f "$stage" "$dest/$name"
