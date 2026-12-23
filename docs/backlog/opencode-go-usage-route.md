# Read OpenCode Go's usage route

Raised 2026-12-21 (owner decision; revised same day).

**Open:** add an `HttpFetch` card on `/usage` refresh:
`GET https://opencode.ai/zen/go/v1/usage` with the Go key as a bearer token,
mapping `usage.rolling|weekly|monthly` (`status`, `percent`, `resetsAt`) to
three meters with their resets, a `403` as no Go subscription. Keep the 429
`GoUsageLimitError` capture (`go_quota.rs`). Delete the card's `unread` source,
its "not read yet" row and `usage_route`.

**What it takes:** fetch/mapping/card changes and tests; detail in
`docs/usage.md#opencode-go` and `#decisions-owner-2026-12-21`.
