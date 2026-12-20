# Usage and quota sources

Where hrdr's usage, cost and quota figures come from.

## Usage sources

OpenCode Go's usage windows (5-hour, weekly, monthly) are computed by OpenCode's
console from `LiteTable` via `queryLiteSubscription`
(`packages/console/core/src/subscription.ts`); the model API `/zen/go/v1/*`
exposes no usage route, only a 429 `GoUsageLimitError` carrying `Retry-After`
and `metadata.limitName`. Command Code bills credits in its Studio/console and
exposes no usage route under `/zen/go/v1` — `/usage` shows local ledger totals
only.
