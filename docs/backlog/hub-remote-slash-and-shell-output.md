# Remote slash and `!` command output is not captured remotely

Raised 2026-12-20.

**Open:** hub prompts route through the TUI's slash/`!` handling, but
output/errors land in local toasts/popups or detached background delivery
instead of the hub transcript, and interactive commands have no non-interactive
form. Command classification, authorization and confirmation policy are also
undefined (plan 21 Slices 12-13).

**What it takes:** capture command output/errors as hub-visible transcript
events, define non-interactive command forms and the authorization/confirmation
policy.
