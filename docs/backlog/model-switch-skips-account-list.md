# `/model` does not check a model against the ChatGPT account's list

2027-01-02

**Open:** `Agent::validate_ref` resolves the reference without `oauth_derived`,
so a keyless `openai://` model on a ChatGPT plan is judged as the built-in API
endpoint: only the models.dev warning, never the account's entitlement check
that startup makes. A model the account does not have is adopted and fails at
its first request.

**What it takes:** apply `oauth_derived` in `validate_ref` as `set_model_ref`
does, with a test, and check that `/model`'s confirmation then refuses or warns
as startup does.

**Evidence:** `validate_ref` in `agent_impl/model.rs`; the account check is in
`validate_identity_with`, behind `is_chatgpt_plan`.
