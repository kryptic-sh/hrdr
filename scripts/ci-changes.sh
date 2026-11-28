#!/usr/bin/env bash
# Reads a pull request's changed paths, one per line, on stdin and prints the
# CI job groups they need, as GitHub step outputs:
#   rust=true  formatting, lints, unused dependencies, tests and the smoke build
#   deps=true  the dependency audits (cargo-deny, cargo-audit)
# Every job runs workspace-wide, so the groups follow the kind of file changed,
# not the crate it lives in. A path no rule names selects the rust group: a new
# kind of file costs a full test run instead of slipping through untested.
set -euo pipefail

rust=false
deps=false
while IFS= read -r path || [ -n "$path" ]; do
  [ -n "$path" ] || continue
  case "$path" in
    # Nothing a pull request job builds or reads: prose, and the packaging
    # manifests only the tag-gated publish jobs use.
    docs/* | CHANGELOG.md | README.md | LICENSE | pkg/*) ;;
    # The workflow itself, this selector, the dependency graph and its
    # policy: everything. The selector is here so a pull request that breaks
    # it cannot skip its own checks.
    .github/* | scripts/ci-changes.sh | \
      Cargo.lock | Cargo.toml | */Cargo.toml | deny.toml | \
      rust-toolchain | rust-toolchain.toml)
      rust=true
      deps=true
      ;;
    *) rust=true ;;
  esac
done

echo "rust=$rust"
echo "deps=$deps"
