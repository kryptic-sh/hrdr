# Command guardrails

Built-in and user-defined command and file guardrails.

## Guardrails

The shell tool mechanically rejects the classic foot-guns before they run —
blanket staging (`git add -A` / `--all` / `.`), force-push (`--force-with-lease`
is allowed), hook skipping (`--no-verify`), destructive git commands
(`reset --hard`, `clean -f`, `checkout/restore .`), interactive commands that
need a TTY, whole-tree deletes (`rm -rf /`, `~`, `.`, `*` — with or without
`sudo`; specific paths stay allowed), and piping downloaded scripts into a shell
(`curl … | sh` → save to a temp file, review, then run). The model gets a
corrective error instead ("stage the files you actually changed"), which is far
more reliable than a prompt rule alone. `sudo` itself is allowed — installing
system packages at the user's request is the user's call — but it can't launder
an otherwise-blocked command.

**They apply only while the session is confined.** In `none`/`yolo` the sandbox
is off and the command rules are off with it — the built-in list and any
`[[guardrails]]` you configured alike — because that mode exists for an agent
you have decided to let do real work (`git stash drop`, `git branch -D`,
`rm -rf` of a project path): refusing it there is exactly the friction the mode
opts out of, not a safety net. `write` and `read` both enforce them.

Reads are deliberately broad — hrdr is meant to run in a codebase you trust, and
a working directory that also lets the model reach a sibling repo or a generated
file just upstream removes a whole class of needless friction; writes are what
the [sandbox](sandbox-guide.md) confines. On top of that, the read tools refuse
known **credential/secret files** — SSH and other private keys, `.env`, cloud
credentials (AWS/GCP/kube/Docker), `.netrc`/`.npmrc`/
`.pypirc`/`.git-credentials`, keystores, and the like — so prompt-injected
content can't have the agent read them out. And `fetch` blocks
internal/loopback/private and cloud-metadata hosts (SSRF), re-checking on every
redirect hop and at connect time so a DNS rebind can't slip through.

Add project- or workflow-specific rules in config; they apply on top of the
built-ins:

```toml
[[guardrails]]
pattern = "\\bnpm\\s+publish\\b"
message = "publishing is manual — never publish from the agent"

[[guardrails]]
pattern = "\\bkubectl\\s+delete\\b"
message = "ask the user before deleting cluster resources"
```

Relatedly, `edit`/`write` refuse to mutate an existing file the model hasn't
read this session — blind edits against guessed content are the top source of
corrupt patches.
