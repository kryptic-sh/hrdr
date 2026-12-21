#!/usr/bin/env bash
# Packages target/<target>/release/hrdr with README.md and LICENSE into
# hrdr-<ref>-<target>.tar.gz and writes its .sha256 beside it.
# Usage: scripts/package-tar-gz.sh <target>
set -euo pipefail

target=$1
# A branch named `wip/x` would put a `/` in the archive name.
tag=${GITHUB_REF_NAME//\//-}
archive="hrdr-${tag}-${target}.tar.gz"
# Start from an empty staging dir: a second package run in the same checkout
# (both darwin targets share the macos job's working tree) must not carry the
# previous run's binary or notes into this archive.
rm -rf dist
mkdir -p dist
cp "target/${target}/release/hrdr" dist/
cp README.md LICENSE dist/
tar -czf "$archive" -C dist .
if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "$archive" > "$archive.sha256"
else
  shasum -a 256 "$archive" > "$archive.sha256"
fi
