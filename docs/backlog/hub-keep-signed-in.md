# The hub page asks for the token in every new tab

Raised 2026-12-27. **Waits on the owner.**

**Open:** the token lives in `sessionStorage` (`TOKEN_KEY` in `App.svelte`), so
every new tab and every start of the installed app asks for it again, 64
characters on a phone. Tailscale mode does not have the problem.

**Options:**

- A checkbox "Keep me signed in on this device", off by default, that uses
  `localStorage`. The token is as good as a shell, so whoever holds the unlocked
  phone controls the sessions.
- Leave it; a QR code at the hub's start would save the typing.
