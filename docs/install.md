# Installation

How to install hrdr, companion tools, and supported platforms.

## Install

Prebuilt binaries for Linux (gnu + musl, x86_64/aarch64), macOS (Apple Silicon),
and Windows ship with every
[GitHub Release](https://github.com/kryptic-sh/hrdr/releases), alongside `.deb`,
`.rpm`, and Alpine `.apk` packages.

```bash
# cargo (any platform with Rust)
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

| Tool                      | Why                                                                                                                                                                                     |
| ------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **bash** (or POSIX `sh`)  | Backs the `shell` tool — lets the model run builds/tests/commands. Required on Windows via WSL or Git Bash.                                                                             |
| **ripgrep** (`rg`)        | The fastest search the model can run through `shell`. The `grep` tool is built in and needs nothing.                                                                                    |
| **git**                   | Repo awareness (branch in the status bar).                                                                                                                                              |
| **`$EDITOR` / `$VISUAL`** | Used by `Ctrl+G` and `/edit` (falls back to `vi`).                                                                                                                                      |
| A **Nerd Font**           | Status-bar icons. Otherwise set `icons = unicode` or `ascii` (config / `--icons` / `$HRDR_ICONS`); for the rest of the TUI see [Terminal capability](tui-guide.md#terminal-capability). |
| **infr** or **llama.cpp** | Only to self-host a model locally — run one yourself (infr or `llama-server`). Not needed with a hosted provider.                                                                       |

`SEARXNG_URL` (optional) points `search` at a SearXNG instance for more reliable
results than the zero-config DuckDuckGo default.

## Platform support

Built and tested in CI on **Linux, macOS, and Windows** (fmt + clippy + tests on
all three). The TUI, model streaming, web tools, theming, clipboard, config
hot-reload, and sessions are cross-platform.

The shell and search tools adapt to the host:

- **Linux / macOS** — `bash` + ripgrep is the typical setup; everything works
  out of the box.
- **Windows** — hrdr targets UNIX workflows, so run it under **WSL**, or install
  **Git for Windows** so the `shell` tool has `bash`. Without one of those there
  is no shell tool and the agent can't run commands (the rest of the TUI still
  works). Add **ripgrep** for the fastest search through the shell.

Sandbox coverage also differs by host: Landlock on Linux, Seatbelt on macOS, and
on Windows Low integrity for `read`-mode shell commands only — in `write` mode
they are not OS-confined there, and hrdr says so once per session. See
[Sandbox](sandbox-guide.md#sandbox).
