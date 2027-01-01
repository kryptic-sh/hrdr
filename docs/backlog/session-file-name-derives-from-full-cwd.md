# A long cwd breaks the session autosave with ENAMETOOLONG

2027-01-01

Found while fixing the statusline e2e harness (coder, 2027-01-01): hrdr names a
session's file after the full collapsed cwd, so a long enough cwd makes the file
name exceed the filesystem's limit. The first autosave then fails loudly —
`session autosave failed — conversation is not safely stored: creating <path>` —
and the session is never persisted.

**Evidence:** reproduced on Linux at a 437-char cwd of seven 56-char components
(the WARN toast was painted over the status row in the statusline e2e, which is
how it surfaced); plausible on Windows long paths, where the same cwd is already
close to the 260-char path limit before the sessions directory is added.

**What it would take:** cap or hash the cwd-derived part of the session file
name in `crates/hrdr-agent` (the session store's naming code), keeping the
existing naming for ordinary cwds so current files still resolve, and test a
long-cwd save round trip.
