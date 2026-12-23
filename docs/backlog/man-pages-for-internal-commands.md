# Man pages for internal commands

Raised 2026-12-22.

**Open:** whether hidden internal commands (`__peer` and its subcommands) get
man pages. Working assumption: no — `generate_to` in the locked `clap_mangen`
skips hidden subcommands, and
[one man page per subcommand](man-page-per-subcommand.md) expects four pages
(`hrdr`, `hrdr-run`, `hrdr-models`, `hrdr-hub`).

**What it takes:** an owner yes/no; if yes, unhide/document them and add their
pages.

**Options:** give hidden internal commands man pages (unhide/document them), or
no pages.

**Recommendation (not an answer):** no — `clap_mangen`'s `generate_to` skips
hidden subcommands, and
[one man page per subcommand](man-page-per-subcommand.md) expects four pages
(`hrdr`, `hrdr-run`, `hrdr-models`, `hrdr-hub`).

**Evidence:** `apps/hrdr/src/cli.rs` (`__peer`, `hide = true`),
`apps/hrdr/src/main.rs` (`--man`).
