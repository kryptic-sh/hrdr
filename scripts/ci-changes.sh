#!/usr/bin/env bash
# Reads a pull request's changed paths, one per line, on stdin and prints the
# CI job groups they need, as GitHub step outputs:
#   rust=true  formatting, lints, unused dependencies, the wasm32 check, tests
#              and the smoke build
#   deps=true  the dependency audits (cargo-deny, cargo-audit)
#   pwa=true   the hub PWA build-freshness, Vitest and Playwright E2E job
# Every job runs workspace-wide, so the groups follow the kind of file changed,
# not the crate it lives in. A path no rule names selects the rust group: a new
# kind of file costs a full test run instead of slipping through untested.
set -euo pipefail

rust=false
deps=false
pwa=false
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
      pwa=true
      ;;
    # The pinned Svelte/Vite hub PWA source, tooling, tests and built assets.
    # The checked-in dist/ output is embedded by build.rs and covered by the
    # hub's Rust HTTP/CSP/asset tests, so select rust as well.
    crates/hrdr-agent/web/hub/*)
      rust=true
      pwa=true
      ;;
    *) rust=true ;;
  esac
done

echo "rust=$rust"
echo "deps=$deps"
echo "pwa=$pwa"
