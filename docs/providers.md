# Providers

How hrdr talks to model providers: streaming, retries, caching, attachments and
vendor-doc facts.

## Streaming paths

- **`hrdr-llm` has three streaming paths** (`client/stream.rs`, `anthropic.rs`,
  `codex.rs`), and an invariant added to one does not reach the other two. This
  produced security finding O4 (duplicate auth header) and a wire log that
  silently covered only one backend. Anything cross-cutting added to the
  client's request path must be checked against the other two.

## Stream timeouts

- **Three separate timeout knobs, each disabled by `0` or `None`:**
  - `request_timeout` (`HRDR_REQUEST_TIMEOUT`, default `300`) is the **TCP/TLS
    connect timeout only**. `Client::set_timeout` applies `connect_timeout` with
    no reqwest `read_timeout` and no overall deadline (unlike `Client::new`,
    which keeps a 300 s overall deadline for out-of-band calls such as model
    listing). Setting `0` disables connect timeout (`set_timeout(None)` used to
    substitute 300 s — fixed here).
  - `stream_ttfb_timeout_secs` (`HRDR_STREAM_TTFB_TIMEOUT_SECS`, default `120`)
    bounds the wait from sending the request to receiving response headers via
    `send_with_ttfb` (`client/timeouts.rs`). It includes prompt-body upload and
    prefill before headers; a slow-prefill model may need a larger value.
  - `stream_idle_timeout_secs` (`HRDR_STREAM_IDLE_TIMEOUT_SECS`, default `60`)
    bounds the gap between streamed body chunks in `sse::next_sse_events`. The
    timer resets on **any body bytes**, so SSE comment keepalives (`: ping`)
    keep a stream alive even with no model tokens — per-chunk idle semantics,
    not a token-progress deadline.
- **All three streaming backends share both helpers.** OpenAI
  (`client/stream.rs`), Anthropic (`anthropic::chat_stream`) and Responses
  (`codex::chat_stream`) all call `send_with_ttfb` and pass
  `StreamTimeouts::idle` to `next_sse_events`. A change to one path's timeout
  wiring must be checked against the other two (same cross-cutting invariant as
  above). Both timers produce typed `ChatErrorKind::Timeout` (`status: None`),
  which `retry::is_transient` retries and `is_context_overflow` never treats as
  overflow. Retry lines label it `stream timeout` (connect) or
  `stream interrupted` (drain).
- **Cancellation and retry budget.** `tokio::time::timeout` is drop-safe and no
  background timer task is spawned, so cancelling a turn (aborting its task, or
  dropping `run_input`'s future) drops the timer and socket promptly. Worst-case
  connect-phase wall time is roughly `HRDR_RETRY_ATTEMPTS` × TTFB timeout plus
  backoff — bound `HRDR_RETRY_ATTEMPTS` if an endpoint needs a tighter ceiling.
- **A retry is announced as a live wait, not a notice row.**
  `RetryBudget::retry` reports each attempt once, before it sleeps, and the turn
  loop turns that into `AgentEvent::Retry(RetryNotice)` — the cause, the whole
  wait, and the attempt number, all from `hrdr_agent::retry_notice`. One wording
  every frontend reads: the TUI counts the wait down on the pane's working row
  (its working-row notes in [tui.md](tui.md)), while `hrdr run` and the hub
  print the same text once with the whole wait (`RetryNotice::message`). The
  hub's `Notice` wire event is unchanged; `hrdr run --json` prints it as the
  live `notice` line — the same `type` and `text`, and no `seq`/`at_ms`, because
  a retry adds no transcript row and so has nothing to stamp. Nothing on screen
  shows a stale number, and a retry the budget refuses (non-transient, or spent)
  ends the turn with its failure as before. A transport failure — no HTTP
  status, so no answer at all — names the endpoint it could not reach
  (`network error at http://127.0.0.1:8080/v1`), so a first message against a
  server that is not listening says which server in the wait itself.
- **Mid-stream retries after visible text stay.** A timeout (or drop) after
  partial text or reasoning was emitted still retries within the shared round
  budget, and the retry's own event runs `hrdr_transcript::apply_retry_boundary`
  — closing an open reply block and settling an open thought — so the restreamed
  reply or reasoning is a block of its own (pinned by
  `a_mid_stream_retry_keeps_the_partial_and_the_reply_apart` and
  `a_mid_stream_idle_timeout_is_retried`). The boundary is persisted as a
  `Record::Retry` line that folds to nothing but runs the same boundary on read,
  so a resumed transcript and the hub PWA's fold split the two blocks as the
  live transcript did (pinned by
  `a_retry_in_the_log_keeps_the_partial_and_the_restreamed_reply_apart` and
  `a_retry_in_the_log_settles_the_thought_it_interrupted`). A "never retry after
  visible output" rule was deliberately not folded in here.

## Wrap-up round wire shape (`--max-steps`)

- **One pacing reminder before the cap.** At the round
  `pacing_nudge_round(max_steps)` names (the earlier of the ~75% mark and five
  rounds before the cap, guaranteeing at least five rounds remain; budgets below
  6 stay quiet), a synthetic user message — `Role::User` /
  `MessageOrigin::Nudge`, so compaction never counts it as a user turn — is
  pushed after that round and before the next request, with a `pacing reminder`
  `Notice` and a history snapshot. It adds no tools and no protocol changes; the
  80% checkpoint note, the three-rounds-left wrap-up note, and the
  tools-stripped wrap-up turn below are unchanged.
- **The wrap-up round omits tools and flattens the tool protocol.** It calls
  `connect_and_drain(&[], RequestHistory::ProtocolFree, …)`: `tools` and
  `tool_choice` are omitted on the wire on every dialect (never `tools: []`, and
  `tool_choice: "none"` without `tools` would itself 400 on OpenAI/Anthropic).
  `flatten_tool_protocol` converts `Role::Tool` to user `[tool result]` text,
  drops `tool_calls`, and strips Anthropic thinking / Responses reasoning items.
  One exception on the wire: a ChatGPT plan's requests (**Responses Lite**
  framing) always insert `input[0]`
  `{"type": "additional_tools", …, "tools": []}` (an empty envelope, not a
  top-level `tools` field). Pinned by
  `the_wrap_up_request_omits_tools_and_the_tool_protocol` and
  `codex_responses_lite_empty_tools_envelope_carries_no_functions`.
- **Hallucinated wrap-up tool calls are ignored.** A model (or gateway-side tool
  parser) can still emit `tool_calls` even with `tools` omitted. The wrap-up
  branch now drops them with a `Notice` naming them before calling
  `ensure_assistant_has_content`, so a tool-calls-only reply becomes
  `"(no response)"` instead of leaving `content: None` and a dangling
  `tool_calls` assistant message in canonical history.
- **If a `go://deepseek-v4.1-flash` wrap-up stall recurs**, diagnose it with the
  wire log (`HRDR_LOG_REQUESTS`) rather than re-adding `tools`. Nothing in the
  omitted-tools, protocol-free body explains a stall by itself; on a model id
  containing `deepseek`, `replays_reasoning_content` grafts `reasoning_content`
  onto assistant messages in flattened histories too (measured existing
  behavior), and a header/idle timeout above now catches a silent upstream stall
  and retries it. The root cause on that specific gateway was **not** reproduced
  offline.

## Anthropic cache breakpoints

- **The prompt's four Anthropic cache breakpoints are all spent** — tools,
  stable prefix, system tail, rolling last message. A fifth means giving one up.
  `SystemPrompt::prefix_len_before(SECTION_ENVIRONMENT)` (a fold over section
  lengths, not a substring search) is what the client carries as
  `system_cache_split`; a resumed session rebuilds the prompt so the split
  matches the installed text.

## Rate-limit admission

Every model request — the main agent's, every sub-agent's, compaction's and the
hub clients' — passes a **per-provider admission gate** in `hrdr-llm`
(`crates/hrdr-llm/src/pacing.rs`, `ProviderGate`) inside `Client::chat_stream`.
It used to be that each request went straight at the provider and retried a 429
on its own (`RetryBudget` is per request), so five sub-agents spawned together
each discovered the same limit and re-collided on the retry.

- **Keyed per provider, never one global limit** (`ProviderKey`): provider name,
  endpoint and a digest of the API key. Only that provider's requests wait on
  its gate. A provider whose policy is unlimited and whose responses carry no
  rate-limit headers never waits at all — a local llama.cpp / infr / Ollama
  endpoint or a self-hosted gateway has no rate limit and must not be throttled.
  The digest is a fingerprint of a secret, so `ProviderKey`'s debug output
  redacts it (`redacted` / `none`). A rotating OAuth access token is left out of
  the key (`Client::set_oauth_key_rotates`, set for a ChatGPT plan): a token
  refresh installs a new `api_key` and must keep the provider's gate, not mint
  one per token.
- **Shared cool-down.** When any request to a provider gets a 429 (over HTTP or
  inside a 200 as a mid-stream error object), `ProviderGate::record_error`
  records "blocked until T" on that provider's gate: `Retry-After` or the
  mid-stream delay where the error carries one, else
  `DEFAULT_RATE_LIMIT_COOLDOWN` (5 s); clamped to `MAX_BACKOFF`. Every other
  request to that provider waits on it instead of each failing on its own, and
  waiters released together are spread over `RELEASE_SPREAD` (400 ms, one slot
  each) so they do not retry in the same instant. A spent account
  (`UsageLimit`), a 500 or a network failure records no cool-down.
- **Concurrency cap.** The permit is held from admission until the response
  headers arrive (or the call fails), not through the stream body: a long stream
  never sits on a slot a later request needs. A cancelled turn drops its guard.
- **Proactive pacing from the provider's own headers**
  (`ProviderGate::record_response_headers`, all three backends): an exhausted
  requests or tokens window (`x-ratelimit-remaining-requests` / `-tokens`, or
  Anthropic's `anthropic-ratelimit-requests-remaining` / `-tokens-remaining`)
  blocks until its reset header (`x-ratelimit-reset-requests` / `-tokens`;
  delta-seconds, `30s`, `6m0s` or RFC 3339), and a partly spent **requests**
  window spaces the requests that remain over the time left (the tokens window
  only blocks, when exhausted). Only the provider whose response carried them is
  paced. Both waits are capped at `HEADER_MAX_WAIT` (the same ceiling as
  `MAX_BACKOFF`), so a reset far in the future — a date years off, or a provider
  that lies — delays a single request by at most `HEADER_MAX_WAIT` (a minute),
  never wedges the provider for the process lifetime; a window that resets drops
  its spacing with it, and a 429 cool-down invalidates the window it
  interrupted, so the next request waits on the policy's spacing alone. An
  expired cool-down is cleared on the next read, so a provider is not left
  looking limited after it has come back.
- **Retry budget interaction.** Waiting on the shared gate happens inside
  `chat_stream`, below `RetryBudget`: a request held by a cool-down another
  request recorded waits and then succeeds on its first attempt, spending no
  retry attempt. A 429 a request receives itself still retries through its own
  budget, honouring the server's `Retry-After` as before.
- **Fan-out stagger.** A batch of sub-agents spawned in one tick takes rising
  `spawn_stagger` slots from its provider's gate (0, then 500 ms apart, capped
  at about two seconds, a little jitter each) and sleeps that delay before its
  first request; a provider with no limit returns zero and a spawn much later
  starts a fresh sequence. See [agents.md](agents.md#what-bounds-a-run). Pinned
  by `two_sub_agents_spawned_in_one_tick_stagger_their_first_requests`
  (`mock_server/subagents/rate_limit.rs`); the steered-continuation path
  (`WorkerStart::Restored`) deliberately takes no slot and has no test of its
  own.
- **Config knobs per provider** in `[providers.<name>]`:
  `max_concurrent_requests` (default `DEFAULT_MAX_CONCURRENT_REQUESTS` = 8 for a
  hosted provider, none for a local one; `0` is explicitly unlimited), and
  `rate_limit_min_spacing_ms`, `rate_limit_requests_per_minute` (a zero spacing
  is no minimum; requests-per-minute must be at least 1). Absent and with no
  rate-limit headers, a provider is unlimited. The policy is derived by
  `provider_gate_policy` and applied wherever the client's identity is written
  (construction and `Agent::adopt_resolved`), so a `/model` switch moves the
  agent to the new provider's gate. See
  [provider-setup.md](provider-setup.md#custom-providers).

Known limit: a provider left on its default is treated as hosted unless its
endpoint is a loopback/local host or its `[providers.<name>]` entry sets
`remote = false` — point a self-hosted gateway at a public hostname and it gets
the default concurrency cap until you set `max_concurrent_requests = 0` or
`remote = false`.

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

- **A 400 is a usage limit only when the error itself says so**
  (`is_spent_account_error`). Anthropic sends one for an empty balance or a
  spend limit, and Command Code when the credits do not cover the request. A
  plain bad request can quote words like "billing", a tool's name for one, so
  only the error's code, its type or the start of its message counts there.
  Known limit: other wordings, a gateway's own prefix before the message
  included, stay a bad request.
- **An error object inside a Chat Completions stream is judged as over HTTP.**
  Its `code` or `status`, where that is a number from 400 to 599, also written
  as a string (`"400"`), becomes `ChatError::status`; any other number is the
  vendor's own and is ignored. Unlike over HTTP, a 413 counts as `Other`, not
  `Overflow`, so only its message can name it an overflow. The Anthropic and
  Responses streams name no status.
- **An unrecognized Anthropic `stop_reason` still reports
  `truncated() == false`.** Deliberate: it now raises a notice naming the value
  (`1871631`), and guessing a direction is wrong either way — folding to `stop`
  hides a truncation, folding to `length` calls a refusal truncated. Revisit
  only if a real reason turns up that wants a fourth answer.

## Starting a failed turn again

Every wake-up (a background report, a watch event, a peer message, the user's
prompt) puts its message into the history before the request. When the request
failed, the message stayed there and nobody answered it until the next wake-up.
On 2026-12-26 a provider answered 402 for an hour, and a session with unread
reports looked healthy all the time. So the TUI starts such a turn again
(`crates/hrdr-tui/src/app/turn_retry.rs`), with no new message, so nothing is
said twice and no tool of the failed turn runs again.

- **What failed decides** (`TurnFailure::of`): a transient error, a spent quota,
  a 402 or a status from 500 up is the provider's and goes on the timer. So is a
  400 that is a usage limit ([above](#retry-and-stop-reason-behaviour)); one in
  other words is only recorded. A 401 needs another key and waits for `/login`
  or a switch. Everything else (400, 403, a hook's block, `max_cost`) is only
  recorded. hrdr's own refusals and a request that is too long are sorted out
  before the text is read for signs of a lost connection, since a hook can say
  "timed out" too. An ACP agent keeps the conversation itself, and sending the
  last message again could say it twice, so its failures are left out. A switch
  to one does not try the turn either when a tool round came last: such a turn
  would send nothing. Known limit: with a report or a `!command`'s note after
  that round, only that is sent and the turn passes as answered. Another: an
  error that the Anthropic or Responses stream reports inside a 200 has no
  status, so a refused key there is only recorded, and so is an empty balance
  unless the stream calls it a rate limit or a server error.
- **Pauses of 5, 10 and 20 minutes, then every 30, for 12 tries** in a row in
  which the turn never finishes. In an unbroken outage the pauses add up to
  about five hours. A turn that failed for another reason ends the outage, and
  so does any request the model answers, also in a turn that fails later or in a
  `/compact`. The next pause then is 5 minutes again, but the tries count on:
  with credits for one request at a time, every try gets an answer and the turn
  still never ends. So only a turn that finishes resets them, or the user with a
  message, a stop or a switch. They are the timer's own tries. A turn that an
  event started does not count, or a busy watch would use them up within
  minutes. `attempts` in the session file counts every failed turn. The pauses
  start when the turn has ended, after the client's own retries. A provider that
  answers 503 costs ten requests with the whole history per try. `max_cost` also
  ends the retries.
- **An event still starts its turn at once.** If that fails too, the pauses go
  on growing. A message from the user, a stop, a switch of the main agent or a
  success starts them anew. A switch tries once at once; a refused one changes
  nothing.
- **A stop is for this turn.** `Esc` twice, `Ctrl+C` on an empty input and the
  hub's cancel request let go of the failed turn, also when it only waits for a
  key, so a later switch does not start it. An event still starts a turn, and if
  that fails because of the provider the retries begin again. Stopping a running
  compaction or `!command` with `Esc` or `Ctrl+C` leaves the failed turn
  waiting. If its time passed during the compaction, it gets a new pause, since
  a stop must not start a turn: as long as the last one, or 5 minutes if the
  model answered the compaction before. The hub's cancel request stops
  everything and says so.
- **What the user is choosing comes first.** A try that is due waits while a
  session, a model, an effort or a login is being picked, or a question about a
  resume is open, since the choice would be refused while a turn runs, or come
  too late for it. Some logins end with the model picker.
- **A running `!command` does not hold a try back**, since its end starts no
  turn. What a command that has ended printed goes with the next try.
- **Meanwhile hrdr asks the model nothing on its own**: no idle nudge, which
  would add a note to the history every time, and no compaction before the
  prompt cache expires. That holds after a 401 and after the last try as well.
- **A retry gets a fresh `max_steps`**, like any turn. `max_cost` is checked
  before each request and ends the retries.
- **Not for `hrdr run`**, which ends with exit code 5 at the first failed turn,
  nor for sub-agents, whose failure is reported to their parent.
- **Not chosen:** marking a report as undelivered again. The idle wake would
  start a turn on every pass of the run loop, and the report would be in the
  history twice. Nor a count of the missed wake-ups on recovery: their messages
  are all in the history, and `failed_turn` and the event log have the number of
  failed turns.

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

- **Responses requests send `"strict": false` on every function tool** (both
  request forms — the ordinary `tools` array and Responses Lite's `functions`
  namespace, one `function_tool` helper in `codex.rs`). The Responses API treats
  an **omitted `strict` as strict-first**, which makes every schema property
  required: a model that fills an optional parameter with its neutral value
  (`""`, `0`) got the call refused. Chat Completions defaults to not strict, and
  Anthropic requests are unchanged.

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

## ChatGPT prompt-cache routing

- **`session-id` header:** a request on the ChatGPT plan login, or to the
  ChatGPT Codex endpoint, carries `session-id: <prompt_cache_key>`, so that a
  conversation's requests reach the same prompt cache. OpenAI does not document
  the header; the open-source Codex client sends it.
- **What was measured** (2027-01-02), on `https://api.openai.com/v1/responses`
  with a ChatGPT sign-in token: without the header 2 of 43 requests that
  repeated a prefix reported cached tokens; with one stable `session-id` per
  conversation every repeat hit. `prompt_cache_key`, `thread-id` or
  `x-codex-turn-state` alone did nothing. The old `chatgpt.com` Codex endpoint
  is expected to behave the same; that is not measured.
- **The value is the cache key,** not the client's session id
  (`Client::set_session_id`), which can be a name the user chose. `/clear` mints
  a new one. No key, no header; a configured `session-id` extra header replaces
  ours; xAI and API-key endpoints do not get it (`apply_chatgpt_session_header`
  in `crates/hrdr-llm/src/client/auth.rs`).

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

- **No client-side image dimension check** (decided 2026-12-23). The vision docs
  cap an image at 8000×8000 px and apply a 2000 px per-image limit once a
  request carries more than 20 images; `image_dimensions` already reads width
  and height for the token estimate, but hrdr reports the provider's error
  rather than inventing a refusal nobody has hit.

## Live smoke test (2026-12-26)

Run with the owner's keys, hrdr 0.35.0, as a few small paid requests after the
expected cost was stated (about $0.01 in all):

- **DeepSeek passed.** A tool-call run that fixed and re-ran a small program,
  and an image read correctly, both on `deepseek-v4-flash`. The DeepSeek slice
  of the smoke-test item is done; the item keeps the rest.
- **OpenAI through the ChatGPT login failed: 401**
  (`chat endpoint returned 401 Unauthorized: {"detail":"Unauthorized"}`); the
  saved login was no longer accepted. The two finds this surfaced are in
  [provider-error-hints](backlog/provider-error-hints.md).
- **OpenAI through the ChatGPT login passed after a new login**, later the same
  day: `openai://gpt-5.6-luna` read an image correctly, and fixed and re-ran a
  small program with tools.
- **Anthropic (image, PDF, head-only summarization) and the PDF over
  chat-completions** need keys that are not on this machine; still open in
  [live-provider-smoke-tests](backlog/live-provider-smoke-tests.md).

## Grok (xAI) support

Requested 2026-12-20. The `xai` provider (alias `grok`), the `grok-acp` ACP
preset and the generic ACP `authenticate` handshake it needs are built.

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
- **The `xai` provider is built.** It is an API-key built-in in
  `BUILTIN_PROVIDERS`, `grok` folds onto `xai` in `PROVIDER_ALIASES`, and
  `builtin_endpoint` carries the endpoint and `XAI_API_KEY`. The generalisation
  of the Responses backend is `detect_backend` in
  `crates/hrdr-llm/src/client/backend.rs`: `api.x.ai` selects
  `Backend::Responses` (renamed from `Backend::Codex`) exactly as the
  `chatgpt.com/…/codex` endpoint does, so requests POST to
  `{base_url}/responses` through the same `codex.rs` code path — streaming
  events, tool calls, the encrypted-reasoning replay, `store: false` — and
  `prompt_cache_key` rides on every request (one key per conversation).
  `provider_auth_state` reports `Key` once a credential resolves, `/login`
  offers an API-key row, and `/usage` keeps it ledger-only with no console link
  (no usage source is investigated). **Not verified live:** every claim about
  what xAI's endpoint returns for these fields rests on the owner's decision
  plus the vendor documentation, not on a request made from this machine; the
  first live run is where it is confirmed.
- **The built-in ACP preset `grok-acp` and the ACP `authenticate` handshake are
  built (2027-01-02).** The preset runs `grok agent stdio` (ACP v1 JSON-RPC,
  listed in the ACP registry/Zed catalog) with `GROK_DISABLE_AUTOUPDATER=1`,
  bills as `subscription`, and carries the non-interactive auth allowlist
  `["xai.api_key", "cached_token"]`. hrdr authenticates an ACP connection with
  Grok Build's own `grok login`/`grok login --device-auth` or `XAI_API_KEY` in
  the child's environment; hrdr never forwards its saved `xai` key into the
  child env. The generic handshake behind it: `AcpServerSpec.auth_methods` (the
  config's `auth_methods` allowlist, ACP providers only),
  `AcpClient::authenticate` with a headless `_meta` (`{"headless": true}`), and
  `authenticate_acp_client` — the allowlisted methods the agent advertised in
  `authMethods`, in allowlist order, stopping at the first that succeeds (so a
  `grok login` user whose `xai.api_key` refuses still authenticates with
  `cached_token`), called after `initialize()` in `ensure_acp_session` and
  `probe_acp_client`. An agent advertising none of the allowlisted methods fails
  the turn with `AcpError::AuthMethodUnavailable` (naming the allowlist and what
  the agent did advertise), and one refusing every allowlisted method reports
  the last refusal — rather than hrdr driving `grok.com`/`oidc`, the interactive
  browser logins. **Not verified live:** the `_meta` key and the advertised
  `authMethods` were not confirmed against a signed-in `grok` binary on this
  machine (an unauthenticated `grok 1.0.121` advertises only `grok.com`); an
  agent that does not know the `_meta` key ignores it per ACP's extension rule.
  Follow-ups: `_meta.grokShell.availableCommands` and unverified live-binary
  capabilities/platform behavior (Windows via PowerShell/WSL).

## Usage sources

What each provider exposes for usage is in [usage.md](usage.md).

## Sign in with ChatGPT

`hrdr_agent::chatgpt_sign_in` implements OpenAI's
[route for open-source apps](https://developers.openai.com/siwc/token-sharing-open-source):
registration and sign-in, ID token validation, the credential file, refresh and
sign-out. The interface is `/login` → **Continue with ChatGPT** (below). It
replaced a login that used the Codex CLI's client id. The rest is in
[the plan](plan/chatgpt-sign-in.md).

With an account signed in, the built-in `openai` without an API key runs on it,
under the same `openai://<model>` names. An API key, or your own
`[providers.openai]`, still comes first. The login decides how requests are
made, never the URL, which an API key shares:

- **Requests** go to `https://api.openai.com/v1/responses` with `store: false`
  and `stream: true`. The prompt is a `developer` message and the tools are in
  `additional_tools`, never `instructions`. `temperature`, `top_p` and
  `max_tokens` are not sent, whatever is configured, and no client-specific
  header is. Replayed reasoning goes without its `id` and `status`. Neither
  `parallel_tool_calls` nor `reasoning.context` is sent, so parallel calls keep
  the API's default, on.
- **Reasoning of another login:** it is encrypted for its account. On
  `invalid_encrypted_content` the reasoning is dropped from the history and the
  request sent again, once.
- **Token:** got for each request, for the account that was active at the turn's
  first. A `401` refreshes once, then asks for a new sign-in. A token endpoint
  that does not answer, a `429` or `5xx` from it and a held lock are retried
  with backoff. An account that declined plan use gets a message, and nothing is
  sent.
- **Credential file:** one that cannot be read keeps `openai` on the plan, and
  requests fail with the reason.
- **Models:** `GET /v1/models`, the rows with `visibility: "list"` in the
  server's order, cached for five minutes per account. A launch model that is
  not listed, where nobody can be asked, becomes `gpt-5.5` if listed, else the
  first listed one.
- **Errors:** a spent quota is not retried and links to
  <https://chatgpt.com/settings/usage>; an unavailable account or usage check is
  retried with backoff.
- **Usage:** tokens are counted and `/usage` shows the account as a subscription
  with a link to the usage page. There are no quota bars: no quota header has
  been seen.

- Once a sign-in is saved, the `openai` entry of the OAuth type, which the
  retired Codex login wrote, is removed from `auth.json` under that file's lock.
  An API key and every other entry stay. A removal that fails does not fail the
  sign-in: hrdr says so, and the next sign-in tries again. Such an entry still
  reads, so a file that holds one keeps its keys.
- Accounts are in `chatgpt-auth.json` beside `auth.json`, one record per issued
  client id. This machine's host id is in `chatgpt-host.json` in the data
  directory, so copying the credentials to another machine does not carry it.
- The callback reaches the machine with the browser. For a remote machine, sign
  in locally and copy `chatgpt-auth.json` across a secure channel.
- A refused code exchange right after registering is retried once with the
  issued id (`Finished::Retry`); a returning sign-in is not retried.
- A declined ChatGPT plan permission is a sign-in with plan use off, not an
  error. `SignInTarget::EnablePlan` asks again with `prompt=consent`, which an
  ordinary sign-in never sends.
- A token is refreshed in the five minutes before it expires. While it still
  works, a caller waits only briefly for that and then uses it, and a refresh
  that did not succeed is not repeated for a minute.
- OpenAI does not document the form of `earliest_refresh_at`: epoch seconds,
  epoch milliseconds and RFC 3339 are read, anything else is ignored. It holds
  back only a refresh of a token that still works.
- The revocation endpoint comes from discovery; the other addresses are
  constants.

### The interface

The words and steps are `hrdr-app`'s (`chatgpt_login.rs`); the TUI draws the
pages.

- **Continue with ChatGPT** opens the browser at once with no saved account.
  With some, it lists them: Enter uses a signed-in one, signs a signed-out one
  in, or asks for the plan permission a declined one lacks (`EnablePlan`); `o`
  signs one out; the last row adds an account. `/logout` signs the active
  account out.
- The browser wait shows `printable_url` (`c` copies it), and says so when no
  browser could be started. Esc cancels. Once the browser has signed in, taking
  the account up is not cancellable.
- **After a sign-in** that puts the plan in use, the session is switched to
  `openai://<model>` under the default model rule above, which is also saved as
  the default; success is said, and the welcome offered, once the switch has
  landed. **After a switch** it keeps the model when the account lists it. The
  `openai` model list is refreshed each time.
- Only signing out the active account moves agents, and hrdr says so when one
  left the plan for an API key.
- **Agents already running on a login are derived again** after a sign-in, a
  sign-out or the removal of the saved key: every live `openai` agent that moves
  onto or off a ChatGPT login, or holds the removed key
  (`Agent::rederive_openai_login`). One holding any other key is left alone,
  since a key from the launch config is not found by resolving the model anew.
- A saved `openai` API key is never removed by signing in or switching: it may
  be the only copy. The account is signed in, requests go on using the key, and
  the page offers "Keep using the API key" (the default) or "Use ChatGPT plan
  (removes the saved OpenAI API key)". The second removes that key and nothing
  else, and only once OpenAI has answered for the account with its model list,
  no `openai` agent is running, the account is still the active one with plan
  use on, and the saved key is still the one there was; otherwise the key stays
  and hrdr says why. A config `api_key` or `$HRDR_API_KEY` that the saved key
  hid comes before the plan at the next launch; the page names `$HRDR_API_KEY`
  when it is set.
- A key from `$OPENAI_API_KEY`, `$HRDR_API_KEY` or the config cannot be removed,
  so hrdr names where it comes from, whether or not plan use is on.
- The first time the plan is really in use, hrdr shows "You're using your
  ChatGPT plan" once, recorded in the credential file when it is on screen.
  While the agent on screen sends on the plan (as it publishes it, not as the
  files suggest), the row above the input says "Using ChatGPT plan" with the
  "Manage usage" link, or that plan use is off.
- Quitting waits, for a limited time, for refreshes and sign-outs in flight.
- `hrdr run` never opens a browser: with no credential, or with plan use off, it
  says to sign in from the TUI.

## Gemini OAuth policy

Never reuse consumer OAuth (Google Clause 6): the supported Gemini paths are the
unmodified `agy acp` / `gemini --acp` over ACP, and a native `gemini://`
provider on direct Google AI Studio API keys.

## Claude ACP policy

Anthropic asks developers of products built on its Agent SDK to authenticate
with API keys, not with a user's Claude.ai login
([legal and compliance](https://code.claude.com/docs/en/legal-and-compliance)).
The shipped `claude-acp` preset follows that (owner, 2027-01-02), and these
rules hold for it:

- hrdr offers no Claude.ai login and advertises no terminal login in
  `initialize` (neither `auth.terminal` nor `_meta["terminal-auth"]`), so the
  adapter lists no login command of its own.
- hrdr itself reads, stores and adds no Claude.ai credential. The adapter does
  inherit hrdr's environment.
- Claude Code runs as published, and hrdr names itself `hrdr` in `clientInfo`.
- The preset passes `--hide-claude-auth` (`CLAUDE_ACP_ARGS`). The adapter then
  hides the claude.ai login and refuses a session or turn that a Free, Pro, Max,
  Ultra or Team plan would pay for; API keys, Console logins, cloud providers
  and Enterprise plans work. hrdr adds what to use instead to that refusal
  (`JsonRpcError::remedy`). Checked 2027-01-02 with the adapter's 0.120.1 and an
  individual plan login: `session/new` is refused.

**Not settled:** the same page says that customers who preinstall or run Claude
Code in their products "may not remove, disable, or restrict any authentication
method built into it". The preset leaves Claude Code itself unchanged but
refuses plan logins, which could be read as restricting one. It follows the
page's API-key rule for Agent SDK products meanwhile; the open question is in
[the backlog](backlog/claude-acp-ask-anthropic.md).

Also read 2027-01-02: the [Usage Policy](https://www.anthropic.com/legal/aup)
("Do Not Abuse Our Platform") and the
[Consumer Terms](https://www.anthropic.com/legal/consumer-terms).

Every ACP preset drives the vendor's own CLI, directly or through an adapter,
under the user's own account. A future preset that wants third-party OAuth must
not copy this shape.

## Startup identity checks

`startup_checks` (`apps/hrdr/src/startup.rs`) recovers only from
`hrdr_agent::NotEntitled`, the ChatGPT account catalog's refusal. A resumed
session sitting on the refused model is also asked rather than failed loudly;
that is deliberate — asking never substitutes a model.

**Startup sends no access pre-flight** (decided 2026-12-23). A revoked API key
or a model-level `403` on OpenAI, OpenRouter, Anthropic or a `[providers.*]`
endpoint is not pre-flighted; it surfaces as a failed turn on the first call
rather than a pre-flight request per launch.
