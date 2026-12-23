# One man page per subcommand

Raised 2026-12-22 (owner chose one page per subcommand).

**Open:** `hrdr --man` renders only the root command
(`clap_mangen::Man::new(Cli::command()).render` in `apps/hrdr/src/main.rs`), and
that page refers to `hrdr-<sub>(1)` pages nobody writes. Every channel already
ships the root man page and the completions (v0.33.0 checked 2026-12-22: file
lists of the .deb, .rpm and .apk; the AUR PKGBUILD and Homebrew formula generate
them at install; Scoop has the PowerShell `$PROFILE` note and stays that way).
The owner chose one page per subcommand: add `--man-dir <DIR>` writing every
page with `clap_mangen::generate_to`, keep `--man` for the root page; `ci.yml`
generates into `pkgext/man/` (and the completions-man archive gets the same
pages), and deb/generate-rpm assets glob `pkgext/man/*.1`; aur-bin, alpine-apk
and brew-tap install every page once `kryptic-sh/actions` release v0.9.0
(`501f4ba0`, `man = "dir"` under `[package.metadata.kryptic]`, every pin moved
in the same commit or before) teaches them to. The v0.9.0 claim was reported,
not checked here, and v0.8.x refuses the key. Assert no two subcommands share a
page name, and act on the flag before config or logging starts. Expect 4 pages
(`hrdr`, `hrdr-run`, `hrdr-models`, `hrdr-hub`); hidden internal commands are
[their own owner item](man-pages-for-internal-commands.md).

**What it takes:** CLI flag, CI/packaging updates and tests.
