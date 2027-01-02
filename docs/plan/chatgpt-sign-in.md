# Sign in with ChatGPT through OpenAI's route for open-source apps

Status: **in progress** (owner, 2027-01-02), on one branch that lands on `main`
as a whole, once a full review ends with no blockers and no nits.

## Why

OpenAI documents how an open-source, locally run app uses a person's ChatGPT
plan:
[Sign in with ChatGPT](https://developers.openai.com/siwc/token-sharing-open-source).
hrdr's login uses the Codex CLI's client id (`OPENAI_CLIENT_ID`) and sends
requests to `https://chatgpt.com/backend-api/codex`. The documented route gives
each user's installation a client id of its own and says of inference "do not
point it at ChatGPT's `backend-api` endpoints". The pages read neither allow nor
forbid reusing Codex's client id.

## What changes

Read 2027-01-02. The route is a preview, so read the pages again before landing.

| Part      | Before                                 | Documented route                                                                    |
| --------- | -------------------------------------- | ----------------------------------------------------------------------------------- |
| Client id | Codex's, fixed                         | `dynamic_agent_client` to register, then the issued id, bound to user and workspace |
| Authorize | `auth.openai.com/oauth/authorize`      | `auth.openai.com/api/accounts/authorize`                                            |
| Token     | `auth.openai.com/oauth/token`          | `auth.openai.com/api/accounts/oauth/token`                                          |
| Callback  | `localhost:1455`                       | `127.0.0.1`, never `localhost`; the port may vary, the path may not                 |
| Scopes    | `openid profile email offline_access`  | the same, `resource.invoke` and `chatgpt.tokens.use.direct`; a `resource`           |
| Identity  | account id read as a routing hint only | validated ID token: signature (JWKS), issuer, audience, expiry, `nonce`; `sub`      |
| Inference | `chatgpt.com/backend-api/codex`        | `https://api.openai.com/v1/responses` with the access token                         |
| Models    | Codex catalog, pinned client version   | `GET https://api.openai.com/v1/models`, shown if `visibility: "list"`               |
| Sign-out  | none (delete `auth.json`)              | revoke the refresh token, clear tokens, keep the client id and host id              |

The starter id is public and belongs in the source. An issued id, the tokens and
the host id stay on the user's machine.

## Slices

1. **TLS on `rustls-graviola`** (owner, 2027-01-02), replacing `aws-lc-rs`, so
   the TLS build needs no C compiler. One installer, called before any client is
   built, tests included. Graviola runs on `x86_64` with AVX2 and ADX and on
   `aarch64` with the crypto extensions (not Raspberry Pi 4 and older): an
   unsupported processor gets a clear error, never a crash. `graviola` also does
   the ID token's signature check.
2. **Live check.** A throwaway probe, not landed, with the owner signing in: the
   model list, a tool round, reasoning effort, replayed
   `reasoning.encrypted_content`, `prompt_cache_key`, images, and any usage
   header. Record the answers here. **If a tool round or replayed reasoning does
   not work, stop and ask the owner.**
3. **Sign-in and credentials.**
   - Registration, callback, exchange, ID token validation and scope check. A
     returning sign-in uses the issued id, `id_token_hint` and an identity
     match.
   - Credentials live in a file of their own, mode `0600`, one record per issued
     id. A new entry type in `auth.json` would make an older hrdr lose sight of
     every key in it, since `load_map_at` drops the whole map on one bad entry.
   - One `ext_agent_host_id` (`urn:uuid:`) per machine, not in the credential
     file, so a copied login does not carry it along.
   - A lock across processes, held over reload, refresh and save: a refresh
     token is used once, and `RefreshCoordinator` only covers one process.
   - A `401` on a token that has not expired yet refreshes once, then asks for a
     new sign-in. Today it fails the turn: a login OpenAI ended three days early
     was seen on 2027-01-02.
   - Plan permission declined: keep the sign-in, mark plan use off, and offer to
     enable it or to use an API key.
   - Tokens, callback URLs and `id_token_hint` never reach a log.
4. **Inference and models.**
   - Route by login kind, not by URL: `is_codex_oauth`, `detect_backend` and
     their callers compare with `CHATGPT_CODEX_BASE_URL` today, and
     `api.openai.com` means Chat Completions for an API key. The credential
     check in [security.md](../security.md) stays as strict.
   - Request body: no `temperature`, `top_p` or `max_output_tokens`, and tools
     in a namespace or as `additional_tools`. Keep `store: false`,
     `stream: true`, `instructions` and full history. xAI shares `build_body`
     and stays as it is.
   - Drop `ChatGPT-Account-Id`; key the model cache on issued id and `sub`.
   - `CHATGPT_DEFAULT_MODEL` may be missing from an account's list: fall back to
     the first listed model.
   - Errors: `subscription_sharing_usage_limit_exceeded` (also mid-stream) is a
     spent quota with no reset time guessed; `_user_not_eligible` is final;
     `_usage_unavailable` and `_user_unavailable` back off, in
     `classify_codex_error` too; a body before the stream may be
     `{"detail": "..."}`.
5. **Interface**, after the
   [UI guidelines](https://developers.openai.com/siwc/ui-ux-guidelines):
   "Continue with ChatGPT" in `/login`, a one-time notice after the first
   sign-in, "Using ChatGPT plan" near the model, "Manage usage"
   (<https://chatgpt.com/settings/usage>) in `/usage` and on a limit error, the
   active account, a choice between saved accounts, and a sign-out command.
6. **Clean-up.** Delete the Codex client id, endpoint, catalog pin and Responses
   Lite code that nothing uses, the "Codex catalog pin" section of `AGENTS.md`,
   its note in `docs/providers.md`, and the
   [usage dashboard item](../backlog/openai-usage-dashboard-parity.md). No
   fallback to the old login: an old credential asks for a new sign-in.
   `Breaking` changelog entries for the login and for the processors slice 1
   drops.

## What the live check found (2027-01-02)

A Python probe signed in on a real ChatGPT plan and ran short requests. The stop
condition of slice 2 is not met: tools and replayed reasoning work.

- **Registration:** both first exchanges, with a newly issued id, were refused
  with `invalid_grant` and no description. The one sign-in then made with the
  saved issued id worked. The cause is unknown. Save the issued id as soon as
  the callback arrives, and on that refusal authorize again with it, once.
- **Callback:** it also carries `iss`, which must match when present. The ID
  token is RS256.
- **Models:** nine listed, `gpt-6.3-astra` first. `gpt-5.5` is not among them.
  An entry has the context window and reasoning levels, and every one says
  `use_responses_lite`.
- **Tools:** a namespace, `additional_tools` and flat function tools were all
  accepted, without the private `x-openai-internal-codex-responses-lite` header.
  `parallel_tool_calls: true` was sent with top-level `tools` only, never in the
  two shapes hrdr sends, so hrdr leaves it out (true is the API's default).
- **Reasoning:** on `gpt-6.3-astra`, `gpt-6.2-sol` and `gpt-5.6-luna`, encrypted
  reasoning came back and was accepted on replay without its `id`. A corrupted
  copy got `invalid_encrypted_content`, so the server does read it.
- **Fields:** `temperature` is refused with `{"detail": "..."}`.
  `max_output_tokens` was accepted once, but the docs say to omit it.
- **Images** work.
- **Usage:** no quota header on a response.
- **Caching needs a `session-id` header.** Without it, 2 of 43 requests that
  repeated a prefix reported cached tokens. With a stable `session-id` per
  conversation, every repeat hit, with all but about 25 tokens cached, on
  `gpt-6.3-astra`, `gpt-6.2-sol` and `gpt-5.6-luna`. `thread-id` alone,
  `x-codex-turn-state` alone and `prompt_cache_key` alone did nothing. OpenAI's
  sign-in pages don't mention the header; the open-source Codex client sends it.
- **Caching also needs the prompt in `input`.** On `gpt-6.2-sol`, text in
  `instructions` is never cached, as OpenAI's
  [caching guide](https://developers.openai.com/api/docs/guides/prompt-caching)
  says of GPT-6.2 and later. A `developer` message after `additional_tools`, the
  layout Responses Lite already uses, is.
- **Busy server:** `subscription_sharing_user_unavailable` came back once in the
  middle of a run, so the retry in slice 4 is needed.

For slice 4: send `session-id` with the value of `prompt_cache_key`, not hrdr's
session id, which a user can name; each agent keeps its own. Always put the
prompt in a `developer` message. Check both in a real hrdr session with tools.

The header is written and reviewed for the old endpoint (`build_request` and
`apply_chatgpt_session_header`, on the local branch `wt/chatgpt-cache-session`).
It lands only with this plan (owner, 2027-01-02), so that one live test covers
both: carry it over and point its endpoint check at the new login. Left from its
review: say in the docs of `Client::set_prompt_cache_key` that the key also goes
out as this header. Found with it: `/clear` keeps the old `prompt_cache_key`,
although the field's doc in `hrdr-agent` says it dies with the history; mint a
new one there.

## Limits to write down for users

- **Over SSH or on a VM:** the callback reaches the machine with the browser, so
  sign in there and copy the credential file across a secure channel.
- If slice 2 finds no usage headers, the ChatGPT quota bars go and `/usage`
  links to OpenAI's page.

## Not covered by what was read

- A self-hosted remote-control page like the hub is not mentioned. Paid or
  remotely hosted apps are told to fill in a form; hrdr and its requests stay on
  the user's machine.
- Which ChatGPT plans are eligible. An account that is not gets a clear error.
- OpenAI's Service Terms, and its terms for the EEA, Switzerland and the UK.
