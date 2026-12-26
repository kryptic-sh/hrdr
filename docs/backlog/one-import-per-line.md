# One import per line in every Rust file

Raised 2026-12-26.

**Decided (owner, 2026-12-26):** hrdr formats its imports one per line, like the
other kryptic-sh Rust repositories, so that changes and merges touch fewer
lines. Not started.

**What waits:** a moment with no open branch, since the reformat touches most
files. `kryptic-sh/actions` v0.11.0 is out; its `rust-checks` takes the input
`fmt-alias: fmtv` beside `fmt: 'true'`, and `.github/workflows/ci.yml` uses
v0.8.1.

**What it takes,** in one push:

1. `.cargo/config.toml` with the alias
   `fmtv = "fmt --all -- --config imports_layout=Vertical"`. `cargo fmtv`
   formats and `cargo fmtv --check` checks. Arguments after the alias go to
   rustfmt, so for `fuzz/`, a workspace of its own, run it from that directory.
2. v0.11.0 with the alias in CI's format steps, and in every script and doc that
   names the format command (`docs/release.md`, `AGENTS.md`).
3. The reformat as a commit with nothing else in it, and after it a
   `.git-blame-ignore-revs` that names its hash.
4. The organisation rules in `AGENTS.md`, synced with the text that names the
   alias.

The prompt templates that name `cargo fmt` stay: they are for the projects hrdr
works on.

**Good to know:** `imports_layout` is unstable
([rustfmt#3361](https://github.com/rust-lang/rustfmt/issues/3361)). According to
the session that prepared this, stable rustfmt takes it on the command line and
ignores it in `rustfmt.toml`; check that first. A plain `cargo fmt` undoes the
layout, so contributors need the alias, and CI has to say so when it fails.
