# `infr serve` API: context-full end, prompt_cache_key, capabilities, branch testing

Raised 2026-12-26 by the owner: `infr serve` is getting a wider API (its plan
`serve-api`), and hrdr should read it. Four pieces, each waiting on infr naming
or documenting its side:

- read a "context full" run ending apart from "output limit", once infr names
  the field;
- send `prompt_cache_key` to infr once its model card says it reads it;
- read capabilities (tools, image input, `reasoning_effort` values) from the
  model card instead of hard-coding them;
- test hrdr against infr's branch before each of infr's landings.

**Evidence:** the owner's plan, 2026-12-26; no infr field names on this tree
yet.
