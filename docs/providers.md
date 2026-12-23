# Providers

How hrdr talks to model providers: streaming, retries, caching, attachments and
vendor-doc facts.

## Streaming paths

- **`hrdr-llm` has three streaming paths** (`client/stream.rs`, `anthropic.rs`,
  `codex.rs`), and an invariant added to one does not reach the other two. This
  produced security finding O4 (duplicate auth header) and a wire log that
  silently covered only one backend. Anything cross-cutting added to the
  client's request path must be checked against the other two.

## Anthropic cache breakpoints

- **The prompt's four Anthropic cache breakpoints are all spent** — tools,
  stable prefix, system tail, rolling last message. A fifth means giving one up.
  `SystemPrompt::prefix_len_before(SECTION_ENVIRONMENT)` (a fold over section
  lengths, not a substring search) is what the client carries as
  `system_cache_split`; a resumed session rebuilds the prompt so the split
  matches the installed text.

## Retry and stop-reason behaviour

- **Every status `classify_status` calls transient has a text needle in
  `is_transient`'s fallback**, 408 and Cloudflare's 522/524 included (owner,
  2026-12-21). The needles read the client's `returned <code>` shape, never a
  bare number. `every_transient_status_has_a_text_fallback` derives the
  transient set from `classify_status` itself, so an arm added without a needle
  fails there.
- **`retry_after_hint` reads a delay in prose, not just `retry-after:`** (owner,
  2026-12-21). A mid-stream rate-limit error arrives inside a 200, which rarely
  carries a `Retry-After` header, so the message text is all there is. The delay
  must follow one of `DELAY_MARKERS` (`retry-after:`, `retry after`, `retry in`,
  `try again in` / `after` / `at`) and is either a number with a unit from
  `DELAY_UNITS` (`12s`, `1.5 seconds`, `250ms`, `7m12s`) or an absolute time
  (RFC 3339 or an IMF-fixdate, read with the crate's own `rfc3339_unix` and
  `imf_fixdate_unix`). A bare number counts as seconds only after
  `retry-after:`; after prose it is as likely a count (`retry after 3 attempts`)
  and is no delay. A past time, like a zero, is no hint, and every value is
  clamped to `MAX_BACKOFF`. The false positives are pinned by
  `retry_after_hint_refuses_numbers_that_are_not_a_delay`.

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

**The replay is to follow the field, not the model name** (owner, 2026-12-21;
not built). The `reasoning_content` graft in `Client::body_json` was keyed on
DeepSeek's host, so every gateway serving DeepSeek (OpenCode Zen, OpenRouter,
Together) dropped the field and got a 400; it now also fires on a wire model id
naming deepseek. Decided: replay `reasoning_content` for any provider that
streams it. The reason the general case was not taken before still stands as a
constraint on the build: after a mid-session model switch, one model's reasoning
must not be sent to another model's API, and nothing on a `ChatMessage` records
which endpoint produced it.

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

- **Codex catalog compatibility pin:** `CODEX_CATALOG_COMPAT_VERSION` in
  `crates/hrdr-agent/src/chatgpt_models.rs` is the Codex client-protocol version
  hrdr declares on the catalog request, not a model allowlist; bump it only
  after validating the protocol at the new version (GitHub issue #2).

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

- **No client-side image dimension check** (decided 2026-12-23). The vision docs
  cap an image at 8000×8000 px and apply a 2000 px per-image limit once a
  request carries more than 20 images; `image_dimensions` already reads width
  and height for the token estimate, but hrdr reports the provider's error
  rather than inventing a refusal nobody has hit.

## Grok (xAI) support

Requested 2026-12-20; not built.

- **No third-party OAuth was found for xAI inference APIs.** xAI documents
  API-key auth (`XAI_API_KEY`), not an OpenAI/ChatGPT-style OAuth login. Grok
  Build CLI (`xai-org/grok-build`, Apache-2.0) has its own OAuth2/OIDC login
  (`auth.x.ai`, browser/device code) with a client id in its Apache-2.0 sources;
  documented OAuth applications are partner-only, require a client secret and
  exclude Grok Build CLI sign-in. Reusing the CLI client id or building OAuth
  without a documented xAI grant needs an explicit owner/legal decision, so no
  OAuth is implemented.
- **Owner decisions (2026-12-20/21):** a built-in `xai` provider (alias `grok`)
  with `XAI_API_KEY`, endpoint `https://api.x.ai/v1`, no hardcoded default model
  or provider-wide effort default, models.dev `xai` catalog and live
  `/v1/models`, and `prompt_cache_key` sent on xAI requests. Implement the xAI
  API on the Responses API now by generalising hrdr's Codex-only Responses
  backend, rather than shipping on Chat Completions first. Key symbols:
  `BUILTIN_PROVIDERS`, `builtin_provider`, `PROVIDER_ALIASES`,
  `ProviderName::is_builtin`/`catalog_key`/`auth_key`, `login_provider_choices`.
- **Plus a built-in ACP preset `grok-acp`** running `grok agent stdio` (ACP v1
  JSON-RPC, listed in the ACP registry/Zed catalog), using Grok Build's own
  `grok login`/`grok login --device-auth` or `XAI_API_KEY` in the environment;
  hrdr never forwards its saved `xai` key into the child env. This needs a
  generic ACP `authenticate` handshake (hrdr never sends it today):
  `AcpServerSpec.auth_methods` plus `ProviderConfig.auth_methods` allowlist,
  `AcpClient::authenticate`, called after `initialize()` in `ensure_acp_session`
  and `probe_acp_client`; Grok advertises `xai.api_key`, `cached_token`,
  `grok.com` and `oidc`, so invoke the non-interactive allowlist
  `["xai.api_key", "cached_token"]` with headless `_meta`, set
  `GROK_DISABLE_AUTOUPDATER=1`, and fail clearly if none is advertised.
  Follow-ups: `_meta.grokShell.availableCommands` and unverified live-binary
  capabilities/platform behavior (Windows via PowerShell/WSL).

## Usage sources

What each provider exposes for usage is in [usage.md](usage.md).

## Gemini OAuth policy

Never reuse consumer OAuth (Google Clause 6): the supported Gemini paths are the
unmodified `agy acp` / `gemini --acp` over ACP, and a native `gemini://`
provider on direct Google AI Studio API keys.

## Startup identity checks

`startup_checks` (`apps/hrdr/src/startup.rs`) recovers only from
`hrdr_agent::NotEntitled`, the ChatGPT account catalog's refusal. A resumed
session sitting on the refused model is also asked rather than failed loudly;
that is deliberate — asking never substitutes a model.

**Startup sends no access pre-flight** (decided 2026-12-23). A revoked API key
or a model-level `403` on OpenAI, OpenRouter, Anthropic or a `[providers.*]`
endpoint is not pre-flighted; it surfaces as a failed turn on the first call
rather than a pre-flight request per launch.
