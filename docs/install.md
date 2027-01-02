# Installation

How to install hrdr, companion tools, and supported platforms.

## Install

Prebuilt binaries for Linux (gnu + musl, x86_64/aarch64), macOS (Apple Silicon
`aarch64-apple-darwin`; no Intel Mac builds), and Windows ship with every
[GitHub Release](https://github.com/kryptic-sh/hrdr/releases). Every release
also ships `.deb` and `.rpm` packages; stable releases also ship Alpine `.apk`
packages and publish to AUR, Homebrew and Scoop — hyphenated prerelease tags
skip those channels and `.apk` (the jobs carry `!contains(github.ref_name, '-')`
in `.github/workflows/ci.yml`).

```bash
# cargo (any platform with Rust 1.99 or newer)
cargo install hrdr

# Homebrew (macOS)
brew install kryptic-sh/tap/hrdr

# AUR (Arch Linux)
yay -S hrdr-bin
paru -S hrdr-bin

# Scoop (Windows)
scoop bucket add kryptic-sh https://github.com/kryptic-sh/scoop-bucket
scoop install hrdr

# Debian/Ubuntu · Fedora — grab the .deb / .rpm from the latest release
sudo dpkg -i hrdr_*.deb
sudo rpm -i hrdr-*.rpm
```

## Recommended companion tools

hrdr works with zero extra tools installed, but the agent is more capable when
these are on `PATH`. It detects what's available and adapts.

| Tool                       | Why                                                                                                                                                                                                                                                                                                             |
| -------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **bash** or **PowerShell** | Back the `shell` tool. On Windows hrdr prefers Git Bash and offers Windows PowerShell beside it, using PowerShell as the default when Git Bash is absent, with Git's `sh` offered only when Git Bash itself is absent (never WSL's `bash.exe`); on Linux/macOS it offers `bash` and POSIX `sh`, bash preferred. |
| **ripgrep** (`rg`)         | Outside `jail` the model searches through the shell, with `rg` when installed, else `grep`. The built-in `grep` tool exists only in `jail` mode, which has no shell.                                                                                                                                            |
| **git**                    | Repo awareness (branch in the status bar) and Git Bash on Windows.                                                                                                                                                                                                                                              |
| **`$EDITOR` / `$VISUAL`**  | Used by `Ctrl+G` to edit the input (falls back to `vi`, or `notepad.exe` on Windows).                                                                                                                                                                                                                           |
| A **Nerd Font**            | Status-bar icons. Otherwise set `icons = unicode` or `ascii` (config / `--icons` / `$HRDR_ICONS`); for the rest of the TUI see [Terminal capability](tui-guide.md#terminal-capability).                                                                                                                         |
| **infr** or **llama.cpp**  | Only to self-host a model locally — run one yourself (infr or `llama-server`). Not needed with a hosted provider.                                                                                                                                                                                               |

`SEARXNG_URL` (optional) points `search` at a SearXNG instance for more reliable
results than the zero-config DuckDuckGo default.

## Platform support

Built and tested in CI on **Linux, macOS, and Windows** (clippy, build, nextest
and doctests on all three through the shared `kryptic-sh/actions/rust-checks`
action, plus leak-guard, smoke-build and release TUI pty steps on all three, and
fmt, doc, audit, deny and machete on Linux). The TUI, model streaming, web
tools, theming, clipboard, config hot-reload, and sessions are cross-platform.
Release builds target four Linux targets (`x86_64`/`aarch64` gnu and musl), one
Windows target (`x86_64-pc-windows-msvc`) and one macOS target
(`aarch64-apple-darwin`) — six targets, with no macOS Intel build.

HTTPS needs a processor with the cryptography instructions
[graviola](https://github.com/ctz/graviola) uses:

- **`x86_64`:** AES, SSSE3, AVX, AVX2, ADX, BMI1, BMI2 and PCLMULQDQ. ADX is the
  usual gap: Intel Core has it from Broadwell (2014-15) and AMD from Zen (2017),
  and some low-end processors lack AVX2.
- **`aarch64`:** NEON, AES, SHA-2 and PMULL (the ARMv8 cryptography extensions,
  which Raspberry Pi 4 and older lack).

Without them no `https` request succeeds; model requests and usage checks fail
with an error naming what is missing. Plain `http`, such as to a local model
server, still works. Building from source for any other architecture is not
supported.

The shell and search tools adapt to the host:

- **Linux / macOS** — `bash` + ripgrep is the typical setup; POSIX `sh` is
  offered beside `bash` (and is the default where `bash` is absent). Outside
  `jail` the model searches through the shell with `rg` when installed, else
  `grep`; the built-in `grep` tool exists only in `jail` mode.
- **Windows** — no WSL is required: hrdr prefers **Git Bash** (found via `git`
  on `PATH` or its install directory, never `C:\Windows\System32\bash.exe`,
  which is WSL's launcher) and offers **Windows PowerShell**
  (`powershell.exe -NoProfile -NonInteractive -Command`) beside it, using
  PowerShell as the default when Git Bash is absent. Git's `sh` is offered only
  when Git Bash itself is absent. Outside `jail` the model searches through the
  shell, with `rg` when installed, else `grep`; the built-in `grep` tool exists
  only in `jail` mode.

Sandbox coverage also differs by host: Landlock on Linux and Seatbelt on macOS
(when sandboxing is on; `none` leaves shell commands unconfined, and `jail` has
no shell), and on Windows Low integrity for `read`-mode shell commands only — in
`write` mode they are not OS-confined there, and hrdr says so once per session.
See [Sandbox](sandbox-guide.md#sandbox).
