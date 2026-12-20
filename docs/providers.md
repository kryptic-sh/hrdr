# Providers

How hrdr talks to model providers: streaming, retries, caching, attachments and
vendor-doc facts.

## Streaming paths

- **`hrdr-llm` has three streaming paths** (`client.rs`, `anthropic.rs`,
  `codex.rs`), and an invariant added to one does not reach the other two. This
  produced security finding O4 (duplicate auth header) and a wire log that
  silently covered only one backend. Anything cross-cutting added to
  `client.rs`'s request path must be checked against the other two.

## Anthropic cache breakpoints

- **The prompt's four Anthropic cache breakpoints are all spent** — tools,
  stable prefix, system tail, rolling last message. A fifth means giving one up.
  `SystemPrompt::prefix_len_before(SECTION_ENVIRONMENT)` (a fold over section
  lengths, not a substring search) is what the client carries as
  `system_cache_split`; a resumed session rebuilds the prompt so the split
  matches the installed text.

## Retry and stop-reason behaviour

- **408/522/524 are retryable only because `classify_status` says so.**
  `is_transient`'s text fallback has needles for the other six transient
  statuses and none for these, so those three arms are the only thing making a
  Cloudflare origin timeout retryable rather than fatal. A test derives the
  unprotected set from real behaviour, so both deleting an arm and quietly
  adding a needle fail loudly. Giving them needles is a behaviour change nobody
  has asked for — decide, don't drift.

- **`retry_after_hint`'s text scan matches exactly one phrasing.** The
  mid-stream half of the rate-limit fix rests on it — a mid-stream error arrives
  inside a 200, which rarely carries `Retry-After`, so the delay usually exists
  only in the message the gateway wrote — and the scan splits on the literal
  `retry-after:` and reads the digits after it. A provider that writes
  `try again in 12s`, `please retry after 12 seconds` or names an absolute time
  is not matched, and hrdr falls back to its own backoff exactly as before.
  Widening it is a parser change with a false-positive surface (any number in
  any error message that happens to follow a matching phrase), so it wants a
  real provider message to justify each spelling added rather than a guess at
  the set. Nobody has collected those messages.

- **An unrecognized Anthropic `stop_reason` still reports
  `truncated() == false`.** Deliberate: it now raises a notice naming the value
  (`1871631`), and guessing a direction is wrong either way — folding to `stop`
  hides a truncation, folding to `length` calls a refusal truncated. Revisit
  only if a real reason turns up that wants a fourth answer.

## Reasoning replay diagnosis

**Worth knowing before diagnosing the next report, because two plausible
explanations were wrong first.** The failure looks intermittent — in the session
that reported it, the main agent survived five requests after a
`reasoning_content`-bearing turn while one sub-agent survived four and failed
the fifth, on the same model, endpoint and codepath. It is not intermittent. The
requirement is per assistant TURN, not per thought: once a conversation is in
thinking mode every assistant message must carry the field, and a turn the model
answered without thinking has none to carry, so a run dies exactly when its
history first contains such a turn. Two theories were entertained and killed by
measurement against the live endpoint: that Zen fans out and only some upstreams
enforce the rule (the error body names one, `Error from provider (Console)`),
and that Zen streams reasoning under the `reasoning` key that `Delta` does not
read — it streams `reasoning_content`, confirmed on the wire. **Replay the
endpoint before theorising**: a two-round tool-calling conversation, once with
the field omitted and once with it present, answers this in one command. Note
also that a model reading its own transcript concluded the model "fails
deterministically at the gateway" and burned two further delegations switching
models on that belief.

## Tool schemas

- **Per-provider tool-JSON-schema rewriting — file, don't build.** Opencode
  rewrites every tool schema per model before the wire, with three quirks and a
  reason each: OpenAI/Azure sanitisation; Moonshot/Kimi strip every sibling key
  of a `$ref` (_"Moonshot expands `$ref` before validation and rejects sibling
  keywords"_) and collapse tuple-style `items`; Gemini converts integer enums to
  string enums. hrdr ships one schema shape to every provider (verified: no
  `sanitize`/`$ref`/`additionalProperties` handling in `hrdr-llm`) and targets a
  **wider** provider spread. _Caveat, strongest in this section:_ **there is no
  evidence hrdr is broken on any provider.** This is a known-good design for
  when a provider rejects a schema, not work.

## Small behaviours worth knowing

- **`parse_imf_fixdate` ignores the weekday.** It splits on `", "` and discards
  the prefix, so `Xyz, 06 Nov 2999 …` parses fine. Laxer than RFC 7231 and
  harmless — the weekday is redundant with the date — but worth knowing before
  someone "fixes" a test that relies on it.

## Attachments

- **What each path may attach is still spelled differently, on purpose.** The
  user writes `@shot.png` and gets `@dir/`, todo refs and `:command` expansion
  with it; the model passes an explicit `attachments: [path]` array. Reusing `@`
  for the model was rejected: the expander lives a crate above `hrdr-agent`,
  swallows every failure (right for a human who can see their own typo, wrong
  for a model that would otherwise delegate a task with no picture), also
  inlines text files, and `@` is ordinary punctuation in prose a model writes.
  Both feed one builder, so the difference is input rather than a second
  implementation — pinned by `the_two_paths_build_the_same_message`.

- **An image is now priced for the endpoint it is bound for** (`TokenTarget` in
  `media.rs`, threaded through `estimate_tokens_in_messages`), which closes the
  "charged at Anthropic's tier for every dialect" entry that stood here. What is
  still an approximation, deliberately:
  - **Anthropic is always charged the high-resolution tier**
    (`HIGH_RES_MAX_EDGE_PX`/`HIGH_RES_MAX_IMAGE_TOKENS`). Which tier a model is
    on is a property of its generation ("Claude 4.7 and later"), and the only
    way to decide it from a model id is a hard-coded name list that goes stale;
    stale here means charging 1568 for an image that costs 4784. Reconsider only
    if models.dev ever publishes the tier.
  - **OpenAI is charged an uncapped 32×32 patch count** (`openai_patch_tokens`),
    which is what `"detail": "auto"` costs on the GPT-5.6 family. The two
    documented under-estimates it cannot see from a width and a height: the
    `-mini`/`-nano` multipliers (×1.62–×2.46), and the tile method used by
    GPT-4o/GPT-4.1/o-series, which scales a _small_ image's short edge up to 768
    px and so charges more than its patches (a 200×200 image is 49 patches here,
    ~765 tokens there). Both would need a per-model table hrdr does not have.
  - **Round-half-to-even is transcribed but not pinned by a vendor number.**
    `div_round_ties_even` follows Anthropic's published reference
    implementation, and `halves_round_to_the_even_neighbour` asserts the rule
    itself — but no image in the published table lands on a tie that changes its
    patch count, so nothing proves the two interact as the vendor's code does.

- **Considered and declined: a temp file for pasted bytes.** They live on the
  composer behind the `Arc` the attachment already holds; dropping the vector is
  the cleanup, where a file would need a lifetime policy for every way a message
  can end and would litter after the first missed one.

## Attachments: vendor-doc audit

Every field of `anthropic_block` / `responses_item` / `openai_part` was checked
against the current vendor docs and matches them; the per-image ceiling was
raised to Anthropic's documented 10 MB (it had been 5 MB, which is the
Bedrock/Google-Cloud number, and hrdr never speaks the Messages API to either).

- **The image-count cap is the conservative branch.** 100 is the documented
  limit for 200k-context models; other models take 600. The gate is handed a
  model name, not a window, so it applies the smaller one.

- **OpenRouter's parser can read a PDF that the model itself cannot, and the
  gate refuses that request first.** `file-parser` turns a PDF into text for any
  model, so a text-only model on OpenRouter could take one — but
  `check_attachments` refuses on the models.dev modality list before the body is
  built, so the plugin only ever rides on requests for models the catalog does
  not know. Widening the gate for one provider means teaching it which provider
  it is talking to, which it deliberately is not; leave it unless someone asks.

- **Doc is silent: whether OpenAI's chat-completions `file.file_data` wants a
  bare base64 string or a `data:` URL.** The API reference says only "The base64
  encoded file data"; the PDF guide's examples are all Responses-API. hrdr sends
  the `data:` URL, which is what OpenRouter documents explicitly for the same
  field, and what the Responses examples use.

- **DeepSeek and OpenCode Zen document nothing about attachments.** DeepSeek's
  chat-completion reference types a user message's `content` as a string with no
  content-part array at all, so its models are text-only and the modality gate
  is what refuses them; Zen's page describes a gateway to other vendors' models
  and never mentions image or file input. Neither claim comes from a vendor
  sentence about attachments, because neither vendor writes one.

## Usage sources

OpenCode Go's usage windows (5-hour, weekly, monthly) are computed by OpenCode's
console from `LiteTable` via `queryLiteSubscription`
(`packages/console/core/src/subscription.ts`); the model API `/zen/go/v1/*`
exposes no usage route, only a 429 `GoUsageLimitError` carrying `Retry-After`
and `metadata.limitName`. Command Code bills credits in its Studio/console and
exposes no usage route under `/zen/go/v1` — `/usage` shows local ledger totals
only.

## Gemini OAuth policy

Never reuse consumer OAuth (Google Clause 6): the supported Gemini paths are the
unmodified `agy acp` / `gemini --acp` over ACP, and a native `gemini://`
provider on direct Google AI Studio API keys.

## Startup identity checks

`startup_checks` (`apps/hrdr/src/main.rs`) recovers only from
`hrdr_agent::NotEntitled`, the ChatGPT account catalog's refusal. A resumed
session sitting on the refused model is also asked rather than failed loudly;
that is deliberate — asking never substitutes a model.
