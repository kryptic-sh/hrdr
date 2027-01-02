use super::*;

pub(super) struct ModelsTool {
    pub(super) runtime: SharedDelegationRuntime,
    pub(super) available: Vec<AvailableModel>,
}

#[async_trait::async_trait]
impl hrdr_tools::Tool for ModelsTool {
    fn name(&self) -> &'static str {
        "models"
    }

    fn description(&self) -> &'static str {
        "What you are running on, and what else you could run on — a drill-down, in three steps: \
         `current` → `providers` → `models`. \
         `current` (default, free): the active provider, model, reasoning effort, and the model \
         delegated `agent` calls use by default. \
         `providers`: one row per provider this session can reach — its name, how many models it \
         offers, the aliases that fold onto it, and `current: true` on the one you are on. \
         Cheap; start here. `providers` and `models` carry `scope`, naming what the list covers. \
         `models`: the rows themselves, but only for something you name — `provider: \"openai\"` \
         for one provider's models, `query: \"sonnet\"` to search provider/id/label across all of \
         them (case-insensitive substring; pass both to do both). One of the two is REQUIRED: the \
         full list is deliberately not dumpable, because a wall of ids is how a half-remembered \
         name gets matched onto the wrong model. In `models` mode a filter that matches \
         nothing carries `result` (`no_match` or `no_reachable_models`) and a `note`. \
         Rows come back as {id, provider, model, label, current}; the `id` is the coupled \
         `provider://model`, and it is what `agent` accepts. A spec is written `canonical://model`; \
         an alias folds onto its canonical name. \
         Call it when the user names a model to delegate to (\"@explorer with big pickle\"): \
         `providers` to see who is reachable, then `models` with a `query` of what they said. \
         Read-only, and it changes nothing — it cannot switch your model."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["current", "providers", "models"],
                    "default": "current"
                },
                "provider": {
                    "type": "string",
                    "description": "mode `models`: list this provider's models (a name from mode `providers`)."
                },
                "query": {
                    "type": "string",
                    "description": "mode `models`: case-insensitive substring, matched against provider, model id and label across every provider."
                }
            },
            "additionalProperties": false
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        let mode = args
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("current");
        if !matches!(mode, "current" | "providers" | "models") {
            bail!("unknown models mode '{mode}' (supported: current, providers, models)");
        }
        // A blank string is not a filter — treated as absent, so `query: ""` cannot
        // become the full dump this tool exists to not be.
        let str_arg = |key: &str| {
            args.get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let provider_arg = str_arg("provider");
        // Lowercased for matching; the original spelling is kept for the note that
        // explains a miss, so it quotes what the caller actually asked for.
        let query_raw = str_arg("query");
        let query = query_raw.as_deref().map(str::to_lowercase);
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let (active_provider, active_model) = (
            runtime.public.reference.provider().as_str().to_string(),
            runtime.public.reference.model().to_string(),
        );
        let default_model = runtime
            .public
            .delegation_enabled
            .then(|| match &runtime.explicit_subagent_model {
                // The spec resolved against the identity in force: a bare id names a
                // model on this provider, a `provider://model` one names its own. A
                // `provider://` that the provider itself cannot answer (it declares no
                // model) resolves to nothing — and is reported as no default, below,
                // rather than silently becoming the model this agent happens to run.
                Some(spec) => spec
                    .apply(&runtime.public.reference)
                    .map(|r| r.model().to_string()),
                None => Some(active_model.clone()),
            })
            .flatten()
            .filter(|m| m != DEFAULT_MODEL);
        let mut warnings = Vec::new();
        if runtime.public.delegation_enabled && default_model.is_none() {
            warnings.push(serde_json::json!({
                "code": "no_default_subagent_model",
                "message": "No concrete default sub-agent model is configured."
            }));
        }
        // Every model this session can reach — built once, for both drill-down modes,
        // and for neither of them on `current`, which stays free.
        let reachable = if mode == "current" {
            Vec::new()
        } else {
            self.reachable_models(&runtime, &active_provider, &active_model, &mut warnings)
                .await
        };
        let mut value = serde_json::json!({
            "provider": active_provider,
            "model": active_model,
            "effort": runtime.public.effort,
            "effective_effort": runtime.public.effort.as_deref().and_then(hrdr_llm::normalize_effort),
            "delegation_enabled": runtime.public.delegation_enabled,
            "default_subagent_model": default_model,
            "warnings": warnings
        });
        if mode == "providers" {
            value["scope"] = MODELS_SCOPE.into();
            value["providers"] = provider_rows(&reachable, &active_provider);
        }
        // Held outside the branch so the truncation pass below can re-fit the rows
        // without rebuilding them.
        let mut shown: Vec<AvailableModel> = Vec::new();
        // Rows the row cap already cut. Carried into the truncation pass so its
        // message counts everything missing, not just its own share.
        let mut dropped = 0usize;
        if mode == "models" {
            let scoped = scope_models(&reachable, provider_arg.as_deref(), query.as_deref())?;
            shown = take_fair(&scoped, MODELS_ROW_CAP);
            dropped = scoped.len() - shown.len();
            value["scope"] = MODELS_SCOPE.into();
            value["models"] = serde_json::Value::Array(
                shown
                    .iter()
                    .map(|m| model_row(m, &active_provider, &active_model))
                    .collect(),
            );
            // An empty row list answers two different questions, and saying which
            // one is the difference between "I could not find it" and "there is
            // nothing here to find". Rows present carry neither field.
            if scoped.is_empty() {
                if reachable.is_empty() {
                    value["result"] = "no_reachable_models".into();
                    value["note"] = "This session has no reachable models to search at all.".into();
                } else {
                    value["result"] = "no_match".into();
                    value["note"] =
                        no_match_note(provider_arg.as_deref(), query_raw.as_deref(), &reachable)
                            .into();
                }
            }
        }
        if dropped > 0 {
            value["warnings"]
                .as_array_mut()
                .expect("array")
                .push(truncation_warning(dropped));
        }
        let mut out = serde_json::to_string_pretty(&value)?;
        if out.len() > ctx.max_output && mode == "models" {
            // Trim to fit. Popping from the tail of a (provider, model)-sorted
            // list would delete whole providers off the end of the alphabet, so
            // the model would conclude `zen` offers nothing. Drop round-robin
            // across providers instead, so each keeps its first choices, and say
            // how many rows went — a silent trim reads as a complete list.
            let warnings = value["warnings"].as_array_mut().expect("array");
            if dropped > 0 {
                // The cap's own count, superseded by the combined one below.
                warnings.pop();
            }
            // Size the envelope with the worst-case message (every row gone, so its
            // digit count is maximal); the real message can only be shorter.
            warnings.push(truncation_warning(dropped + shown.len()));
            let mut envelope = value.clone();
            envelope["models"] = serde_json::Value::Array(Vec::new());
            let base_len = serde_json::to_string_pretty(&envelope)?.len();
            let mut budget = ctx.max_output.saturating_sub(base_len);
            loop {
                let (kept, cut) =
                    fit_models_to_budget(&shown, budget, &active_provider, &active_model)?;
                let warnings = value["warnings"].as_array_mut().expect("array");
                warnings.pop();
                warnings.push(truncation_warning(dropped + cut));
                value["models"] = serde_json::Value::Array(kept);
                out = serde_json::to_string_pretty(&value)?;
                if out.len() <= ctx.max_output {
                    break;
                }
                let overflow = out.len() - ctx.max_output;
                if budget == 0 {
                    anyhow::bail!(
                        "models output limit ({}) is too small for valid JSON (needs {} bytes)",
                        ctx.max_output,
                        out.len()
                    );
                }
                // Re-run the same round-robin selector with a smaller budget.
                // This preserves provider fairness instead of popping sorted tail
                // rows to compensate for whole-document pretty indentation.
                budget = budget.saturating_sub(overflow.max(1));
            }
        }
        Ok(out)
    }
}

impl ModelsTool {
    /// Every model this session can reach, as the drill-down modes see it: the
    /// configured/catalog rows, with a live ChatGPT **account** catalog replacing the
    /// static `openai` presets when the session is on the Codex endpoint (that list is
    /// the account's own answer to "what may I run"). Sorted by `(provider, model)`,
    /// with the placeholder model dropped and the session's own model guaranteed
    /// present — so exactly one row can carry `current: true`.
    ///
    /// Catalog-freshness problems are appended to `warnings` rather than raised: a
    /// stale list is still worth reading, and a caller asking what it can run must not
    /// be told nothing at all.
    async fn reachable_models(
        &self,
        runtime: &DelegationRuntime,
        active_provider: &str,
        active_model: &str,
        warnings: &mut Vec<serde_json::Value>,
    ) -> Vec<AvailableModel> {
        let mut available = self.available.clone();
        let resolved = &runtime.endpoint.resolved;
        let account_catalog = if resolved.is_chatgpt_plan() {
            Some(Ok(chatgpt_plan_model_catalog(false).await))
        } else if resolved.is_codex_oauth() {
            Some(
                match coordinated_oauth_access(resolved.kind(), resolved.base_url()).await {
                    Ok(access) => Ok(chatgpt_model_catalog(&access, false).await),
                    Err(err) => Err(err),
                },
            )
        } else {
            None
        };
        if let Some(account_catalog) = account_catalog {
            match account_catalog {
                Ok(catalog) => {
                    // On the Codex endpoint the provider in force is the merged
                    // `openai`. Replace its static preset rows with the live
                    // account catalog, labelled with that same name so the rows
                    // match the `provider` field in this payload (a row the model
                    // reads back must name a provider that resolves).
                    available.retain(|m| m.provider != active_provider);
                    available.extend(
                        catalog
                            .models
                            .into_iter()
                            .filter(|model| model.picker_visible)
                            .map(|m| AvailableModel {
                                provider: active_provider.to_string(),
                                model: m.slug,
                                label: m.label,
                                source: ModelSource::AccountCatalog,
                            }),
                    );
                    match catalog.source {
                        CatalogSource::Fresh => {}
                        CatalogSource::Stale => warnings.push(serde_json::json!({
                            "code": "chatgpt_catalog_stale",
                            "message": catalog.warning.unwrap_or_else(|| "Using stale ChatGPT model catalog.".to_string())
                        })),
                        CatalogSource::BuiltInFallback => warnings.push(serde_json::json!({
                            "code": "chatgpt_catalog_fallback",
                            "message": catalog.warning.unwrap_or_else(|| "Using built-in ChatGPT model fallback.".to_string())
                        })),
                    }
                }
                Err(err) => warnings.push(serde_json::json!({
                    "code": "chatgpt_catalog_fallback",
                    "message": format!("ChatGPT model catalog unavailable: {err}")
                })),
            }
        }
        if active_model != DEFAULT_MODEL
            && !available
                .iter()
                .any(|m| m.provider == active_provider && m.model == active_model)
        {
            available.push(AvailableModel {
                provider: active_provider.to_string(),
                label: active_model.to_string(),
                model: active_model.to_string(),
                source: ModelSource::Configured,
            });
        }
        available.sort_by(|a, b| (&a.provider, &a.model).cmp(&(&b.provider, &b.model)));
        available.retain(|m| m.model != DEFAULT_MODEL);
        available
    }
}

/// How many `models` rows one call returns before it starts asking for a narrower
/// query. The tool is a drill-down, not a dump: a wall of ids costs context AND is
/// exactly what makes a half-remembered name get matched onto the wrong model.
const MODELS_ROW_CAP: usize = 50;

/// What `providers` and `models` list: the providers this session can reach, not
/// every provider hrdr knows. Stated in the payload because one row otherwise
/// reads as "the only provider that exists".
const MODELS_SCOPE: &str = "The providers this session could reach when it started, from its \
                            config, credentials and presets — `hrdr models` and the `/model` \
                            picker recompute the same set, and models.dev knows providers this \
                            session is not set up for.";

/// One `models` row: the coupled id `task` takes, the pair it decomposes to, the
/// friendly label, where it came from — and whether it is the row the agent is
/// *itself* running on.
///
/// The same pair is in the payload's `provider`/`model` fields, but a caller
/// scanning rows to pick a model for delegation reads the rows, not the envelope —
/// and the answer to "which provider should I keep the sub-agent on" is right there
/// in the row.
fn model_row(m: &AvailableModel, active_provider: &str, active_model: &str) -> serde_json::Value {
    serde_json::json!({
        "id": model_row_id(&m.provider, &m.model),
        "provider": m.provider,
        "model": m.model,
        "label": m.label,
        "source": m.source,
        "current": active_provider == m.provider && active_model == m.model
    })
}

/// The `providers` mode's answer: who is reachable, how many models each offers, and
/// which one this session is on — the cheap first step of the drill-down, and the
/// only way to learn a name `models`' `provider` argument will accept.
///
/// `rows` must be sorted by `(provider, model)`, so a provider's rows are adjacent.
fn provider_rows(rows: &[AvailableModel], active_provider: &str) -> serde_json::Value {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for m in rows {
        match counts.last_mut() {
            Some((provider, n)) if *provider == m.provider.as_str() => *n += 1,
            _ => counts.push((m.provider.as_str(), 1)),
        }
    }
    serde_json::Value::Array(
        counts
            .into_iter()
            .map(|(provider, models)| {
                serde_json::json!({
                    "provider": provider,
                    "aliases": model_ref::aliases_of(provider),
                    "models": models,
                    "current": provider == active_provider
                })
            })
            .collect(),
    )
}

/// Narrow `rows` to what the caller asked for — and refuse to answer when they asked
/// for everything.
///
/// The refusal is the feature. `mode: "available"` used to return every reachable
/// model, which was both a large result to carry and the thing that made
/// hallucination easy: given a wall of ids, a half-remembered name gets
/// pattern-matched onto whichever one looks closest. Naming a provider or a query
/// makes the caller commit to what it is actually looking for.
///
/// A filter that matches nothing — an unknown provider included — is an EMPTY
/// result, not an error: the caller explains it with `result`/`note` so "not
/// reachable here" is not read as "does not exist".
fn scope_models(
    rows: &[AvailableModel],
    provider: Option<&str>,
    query: Option<&str>,
) -> Result<Vec<AvailableModel>> {
    if provider.is_none() && query.is_none() {
        bail!(
            "pass `provider` (see mode: providers) or `query` to search \
             — the full list is deliberately not dumpable"
        );
    }
    let mut out = rows.to_vec();
    if let Some(p) = provider {
        // Canonical, so an alias reaches the rows it folds onto: `anthropic` finds
        // `claude`'s, rather than reading as a provider that does not exist.
        let canonical = ProviderName::new(p).as_str().to_string();
        out.retain(|m| m.provider == canonical);
    }
    if let Some(q) = query {
        out.retain(|m| {
            m.provider.to_lowercase().contains(q)
                || m.model.to_lowercase().contains(q)
                || m.label.to_lowercase().contains(q)
        });
    }
    Ok(out)
}

/// A `models` row's **actionable** field: the coupled `provider://model` identity,
/// exactly as the `task` tool's one `model` argument wants it.
///
/// `task` takes ONE model argument, and it is a [`ModelSpec`]: a bare id means "that
/// model, on the provider I am already on". So an agent that reads a row's `model`
/// and delegates with it — the obvious thing to do, and what the prompt used to say —
/// silently runs another provider's model on its OWN endpoint. Handing it the pair
/// already coupled means there is nothing to compose, and so nothing to compose wrong:
/// copy `id` into `model` and the identity survives the hop.
fn model_row_id(provider: &str, model: &str) -> String {
    ModelRef::new(ProviderName::new(provider), model)
        .map_or_else(|_| model.to_string(), |r| r.to_string())
}

/// The `models_truncated` warning, naming how many rows were left out and how to see
/// them: a partial list the caller reads as exhaustive is worse than a short one.
fn truncation_warning(dropped: usize) -> serde_json::Value {
    serde_json::json!({
        "code": "models_truncated",
        "message": format!(
            "{dropped} more model row(s) — narrow with `query` (or scope with `provider`); \
             the rows shown are a fair sample across providers, not the full list."
        )
    })
}

/// The `models` `note` for an empty, filtered result: which filter was applied,
/// and why "nothing matched here" is not "nothing exists". The reachable
/// providers are named so an unknown or empty `provider` argument has somewhere
/// to go next.
fn no_match_note(
    provider: Option<&str>,
    query: Option<&str>,
    reachable: &[AvailableModel],
) -> String {
    let mut filters = Vec::new();
    if let Some(p) = provider {
        filters.push(format!("provider '{p}'"));
    }
    if let Some(q) = query {
        filters.push(format!("query '{q}'"));
    }
    let mut known: Vec<&str> = reachable.iter().map(|m| m.provider.as_str()).collect();
    known.dedup();
    format!(
        "No reachable model matches {}. This does not mean no such model exists: this \
         session lists only the providers it can reach, and models.dev carries others. \
         Providers this session lists: {}.",
        filters.join(" and "),
        known.join(", ")
    )
}

/// Row indices grouped by provider, preserving each provider's order. `rows` must be
/// sorted by `(provider, model)`. Shared by the two fair-selection passes below, so
/// "fair" means the same thing in both.
fn provider_groups(rows: &[AvailableModel]) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut group_of: HashMap<&str, usize> = HashMap::new();
    for (i, m) in rows.iter().enumerate() {
        let g = *group_of.entry(m.provider.as_str()).or_insert_with_key(|_| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[g].push(i);
    }
    groups
}

/// At most `cap` rows, taken **round-robin across providers** rather than off the
/// head of the sorted list: a `query` that spans providers must not answer "`zen`
/// offers nothing" just because the alphabet ran out first. Every provider keeps its
/// first row before any provider gets its second.
///
/// `rows` must be sorted by `(provider, model)`; the result keeps that order.
fn take_fair(rows: &[AvailableModel], cap: usize) -> Vec<AvailableModel> {
    if rows.len() <= cap {
        return rows.to_vec();
    }
    let groups = provider_groups(rows);
    let mut keep = vec![false; rows.len()];
    let mut kept = 0usize;
    let mut rank = 0usize;
    while kept < cap {
        let mut any_at_rank = false;
        for g in &groups {
            let Some(&i) = g.get(rank) else { continue };
            any_at_rank = true;
            keep[i] = true;
            kept += 1;
            if kept == cap {
                break;
            }
        }
        if !any_at_rank {
            break;
        }
        rank += 1;
    }
    rows.iter()
        .zip(keep)
        .filter(|(_, keep)| *keep)
        .map(|(m, _)| m.clone())
        .collect()
}

/// Select as many model rows as fit in `budget` bytes, dropping **round-robin
/// across providers** rather than off the tail of the sorted list — otherwise the
/// providers sorted last (`zen`, …) would vanish entirely and the model would
/// conclude they offer no models at all. Every provider keeps its first row
/// before any provider gets its second.
///
/// Returns the kept rows in `(provider, model)` order and the number dropped.
/// `rows` must already be sorted by `(provider, model)`.
fn fit_models_to_budget(
    rows: &[AvailableModel],
    budget: usize,
    active_provider: &str,
    active_model: &str,
) -> Result<(Vec<serde_json::Value>, usize)> {
    // Serialize each row once: repeated whole-document re-serialization per
    // dropped row is quadratic, and this list can be large.
    let encoded: Vec<(usize, serde_json::Value, usize)> = rows
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let v = model_row(m, active_provider, active_model);
            let len = serde_json::to_string_pretty(&v).map(|s| s.len())?;
            Ok((i, v, len))
        })
        .collect::<Result<_>>()?;

    let groups = provider_groups(rows);

    // Round-robin: rank 0 of every provider, then rank 1, and so on. A row that
    // does not fit is dropped, but a later (smaller) row may still fit.
    let mut keep = vec![false; rows.len()];
    let mut used = 0usize;
    let mut kept_count = 0usize;
    let mut rank = 0usize;
    loop {
        let mut any_at_rank = false;
        for g in &groups {
            let Some(&i) = g.get(rank) else { continue };
            any_at_rank = true;
            // +1 for the comma separator this row adds to the array.
            let cost = encoded[i].2 + usize::from(kept_count > 0);
            if used + cost <= budget {
                used += cost;
                keep[i] = true;
                kept_count += 1;
            }
        }
        if !any_at_rank {
            break;
        }
        rank += 1;
    }

    let kept: Vec<serde_json::Value> = encoded
        .into_iter()
        .filter(|(i, _, _)| keep[*i])
        .map(|(_, v, _)| v)
        .collect();
    let dropped = rows.len() - kept.len();
    Ok((kept, dropped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_ref::r;
    use hrdr_tools::Tool;

    /// Extract the JSON body from a tool result, unwrapping the default
    /// `<untrusted-content-…>` envelope when one is present.
    fn models_body(out: &str) -> &str {
        if !out.starts_with("<untrusted-content-") {
            return out;
        }
        let (_, after_open) = out.split_once(">\n").expect("envelope header");
        let (body, _) = after_open
            .split_once("\n</untrusted-content-")
            .expect("envelope footer");
        body
    }

    fn models_json(out: &str) -> serde_json::Value {
        serde_json::from_str(models_body(out)).expect("valid JSON in tool result")
    }

    #[tokio::test]
    async fn models_reports_live_state_without_secrets() {
        let mut agent = Agent::new(AgentConfig {
            model: r("openai://old"),
            effort: Some("high".to_string()),
            api_key: Some("top-secret".to_string()),
            ..Default::default()
        })
        .unwrap();
        agent.set_model_ref(r("openai://new")).unwrap();
        let out = agent
            .tools
            .execute("models", serde_json::json!({}), &agent.ctx)
            .await
            .unwrap();
        let value = models_json(&out);
        assert_eq!(value["model"], "new");
        assert_eq!(value["effort"], "high");
        assert_eq!(value["effective_effort"], "high");
        assert_eq!(value["default_subagent_model"], "new");
        assert!(!out.contains("top-secret"));
        // `current` is free: it lists neither providers nor rows.
        assert!(value.get("models").is_none());
        assert!(value.get("providers").is_none());
    }

    /// The `models` rows flag the model the agent is itself running on, and the
    /// prompt tells it what that flag is for.
    ///
    /// "@explorer the codebase using big pickle" names the model the *sub-agent*
    /// should run on. To honour it, the agent has to turn a human name into an id
    /// (`models` → the row that matches) and then decide which provider to run it
    /// on. The answer is almost always "the one I am already on" — same endpoint,
    /// same key, same bill — and the `current: true` row is how it knows which that
    /// is without trusting its own memory of the session.
    #[tokio::test]
    async fn models_flags_the_row_the_agent_is_running_on() {
        let agent = Agent::new(AgentConfig {
            model: r("openai://gpt-5"),
            api_key: Some("k".to_string()),
            ..Default::default()
        })
        .unwrap();
        let out = agent
            .tools
            .execute(
                "models",
                serde_json::json!({"mode": "models", "provider": "openai"}),
                &agent.ctx,
            )
            .await
            .unwrap();
        let value = models_json(&out);
        let rows = value["models"].as_array().expect("rows");

        let current: Vec<&serde_json::Value> = rows
            .iter()
            .filter(|r| r["current"] == serde_json::Value::Bool(true))
            .collect();
        assert_eq!(
            current.len(),
            1,
            "exactly one row is the one we're on: {out}"
        );
        assert_eq!(current[0]["provider"], "openai");
        assert_eq!(current[0]["model"], "gpt-5");
        // Every other row is explicitly *not* current — a missing flag would read
        // as "unknown" rather than "no".
        assert!(
            rows.iter().all(|r| r["current"].is_boolean()),
            "every row answers the question: {out}"
        );
    }

    #[tokio::test]
    async fn models_output_is_pretty_and_truncation_stays_bounded() {
        let mut agent = Agent::new(AgentConfig {
            model: r("openai://gpt-5"),
            api_key: Some("k".to_string()),
            ..Default::default()
        })
        .unwrap();
        let current = agent
            .tools
            .execute("models", serde_json::json!({}), &agent.ctx)
            .await
            .unwrap();
        assert!(
            models_body(&current).contains('\n'),
            "pretty JSON must be multiline"
        );
        models_json(&current);

        // The envelope carries `scope` now, so the smallest honest budget is a
        // little larger than it was; the bound is still what this asserts.
        // `max_output` bounds the tool's own payload, before registry wrapping.
        agent.ctx.max_output = 900;
        let listed = agent
            .tools
            .execute(
                "models",
                serde_json::json!({"mode": "models", "provider": "openai"}),
                &agent.ctx,
            )
            .await
            .unwrap();
        assert!(
            models_body(&listed).len() <= agent.ctx.max_output,
            "{listed}"
        );
        models_json(&listed);

        agent.ctx.max_output = 1;
        let err = agent
            .tools
            .execute(
                "models",
                serde_json::json!({"mode": "models", "provider": "openai"}),
                &agent.ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("too small for valid JSON"));
    }

    /// The drill-down's shape, end to end: `current` → `providers` →
    /// `models(provider=…)` / `models(query=…)`, and the refusal that makes it a
    /// drill-down at all.
    ///
    /// The old `available` mode returned EVERY reachable model. That is a large result
    /// to carry, and — worse — a wall of ids is exactly what turns "delegate to big
    /// pickle" into a confident match on whichever id looks closest. So the full list
    /// is not obtainable: name a provider, or say what you are looking for.
    #[tokio::test]
    async fn models_drills_down_and_refuses_to_dump_the_whole_list() {
        let agent = Agent::new(AgentConfig {
            model: r("openai://gpt-5"),
            api_key: Some("k".to_string()),
            ..Default::default()
        })
        .unwrap();
        let call = async |args: serde_json::Value| {
            agent
                .tools
                .execute("models", args, &agent.ctx)
                .await
                .map(|out| models_json(&out))
        };

        // `providers`: one row each, with a count, and the session's own flagged.
        let value = call(serde_json::json!({"mode": "providers"}))
            .await
            .unwrap();
        let providers = value["providers"].as_array().expect("provider rows");
        assert!(!providers.is_empty(), "{value}");
        for row in providers {
            assert!(row["provider"].is_string(), "{row}");
            assert!(row["models"].as_u64().unwrap() >= 1, "{row}");
            assert!(row["current"].is_boolean(), "{row}");
        }
        let current: Vec<&serde_json::Value> =
            providers.iter().filter(|r| r["current"] == true).collect();
        assert_eq!(current.len(), 1, "exactly one provider is ours: {value}");
        assert_eq!(current[0]["provider"], "openai");
        // Cheap by construction: no rows ride along with the counts.
        assert!(value.get("models").is_none());

        // `models` with neither filter: refused, and the message says how to narrow.
        let err = call(serde_json::json!({"mode": "models"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("pass `provider`"), "{err}");
        assert!(err.contains("or `query`"), "{err}");
        assert!(err.contains("deliberately not dumpable"), "{err}");
        // A blank string is not a filter — it must not become the dump either.
        for blank in [
            serde_json::json!({"mode": "models", "query": "   "}),
            serde_json::json!({"mode": "models", "provider": ""}),
        ] {
            assert!(
                call(blank)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("pass `provider`"),
                "an empty filter is no filter",
            );
        }

        // `models(query=…)`: matched case-insensitively against provider/id/label.
        // `gpt-5` is the session's own model, so this row exists whatever the cached
        // models.dev catalog happens to hold.
        let value = call(serde_json::json!({"mode": "models", "query": "GPT-5"}))
            .await
            .unwrap();
        let rows = value["models"].as_array().expect("rows");
        assert!(
            rows.iter()
                .any(|r| r["model"] == "gpt-5" && r["current"] == true),
            "{value}"
        );
        assert!(
            rows.iter().all(|r| {
                ["provider", "model", "label"]
                    .iter()
                    .any(|k| r[k].as_str().unwrap().to_lowercase().contains("gpt-5"))
            }),
            "every row matches the query: {value}"
        );

        // A provider this session doesn't list is an empty result with an
        // explanation — not an error, and not silence: it names the filter and the
        // providers it does list, so "not reachable here" is not read as "nonexistent".
        let value = call(serde_json::json!({"mode": "models", "provider": "ghost"}))
            .await
            .unwrap();
        assert_eq!(value["models"].as_array().unwrap().len(), 0, "{value}");
        assert_eq!(value["result"], "no_match", "{value}");
        let note = value["note"].as_str().expect("a note explains the miss");
        assert!(note.contains("provider 'ghost'"), "{note}");
        assert!(note.contains("no such model exists"), "{note}");
        assert!(
            note.contains("openai"),
            "it names what IS reachable: {note}"
        );

        // And an unknown mode names the three that exist.
        let err = call(serde_json::json!({"mode": "available"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown models mode 'available'"), "{err}");
        assert!(err.contains("current, providers, models"), "{err}");
    }

    /// `providers` says what its list is: the providers this session can reach,
    /// not every provider hrdr knows. `current` is free and carries no scope.
    #[tokio::test]
    async fn the_providers_payload_states_its_scope() {
        let agent = Agent::new(AgentConfig {
            model: r("openai://gpt-5"),
            api_key: Some("k".to_string()),
            ..Default::default()
        })
        .unwrap();
        let out = agent
            .tools
            .execute(
                "models",
                serde_json::json!({"mode": "providers"}),
                &agent.ctx,
            )
            .await
            .unwrap();
        let value = models_json(&out);
        let scope = value["scope"]
            .as_str()
            .expect("the providers list states its scope");
        assert!(scope.contains("could reach"), "{scope}");
        assert!(scope.contains("hrdr models"), "{scope}");
        assert!(
            scope.contains("not set up for"),
            "and where the wider list lives: {scope}"
        );

        let current_out = agent
            .tools
            .execute("models", serde_json::json!({}), &agent.ctx)
            .await
            .unwrap();
        let current = models_json(&current_out);
        assert!(
            current.get("scope").is_none(),
            "`current` is free and unchanged: {current}"
        );
    }

    /// An empty `models` result explains which question it answered: a filter that
    /// matched nothing is not "no such model exists". A normal match carries
    /// neither `result` nor `note`.
    #[tokio::test]
    async fn an_empty_model_query_says_why_it_matched_nothing() {
        let agent = Agent::new(AgentConfig {
            model: r("openai://gpt-5"),
            api_key: Some("k".to_string()),
            ..Default::default()
        })
        .unwrap();
        let call = async |args: serde_json::Value| {
            agent
                .tools
                .execute("models", args, &agent.ctx)
                .await
                .map(|out| models_json(&out))
        };

        let miss = call(serde_json::json!({
            "mode": "models",
            "query": "definitely-not-a-model"
        }))
        .await
        .unwrap();
        assert!(miss["models"].as_array().unwrap().is_empty(), "{miss}");
        assert_eq!(miss["result"], "no_match", "{miss}");
        let note = miss["note"].as_str().expect("a note explains the miss");
        assert!(note.contains("definitely-not-a-model"), "{note}");
        assert!(note.contains("no such model exists"), "{note}");
        assert!(
            note.contains("models.dev carries others"),
            "it says where the wider list is: {note}"
        );
        assert!(miss["scope"].is_string(), "the scope still rides along");

        let hit = call(serde_json::json!({
            "mode": "models",
            "query": "gpt-5"
        }))
        .await
        .unwrap();
        assert!(!hit["models"].as_array().unwrap().is_empty(), "{hit}");
        assert!(
            hit.get("result").is_none() && hit.get("note").is_none(),
            "a normal match needs no explanation: {hit}"
        );
    }

    /// A session with no reachable rows says so, rather than leaving an empty list
    /// to be read as "no match".
    #[tokio::test]
    async fn an_empty_reachable_set_says_so() {
        let agent = Agent::new(AgentConfig {
            // The placeholder model is dropped from the reachable set, and the tool
            // below is given no rows at all — a session with nothing to search.
            model: r("local://default"),
            ..Default::default()
        })
        .unwrap();
        let tool = super::ModelsTool {
            runtime: Arc::clone(&agent.delegation_runtime),
            available: Vec::new(),
        };
        let out = tool
            .execute(
                serde_json::json!({"mode": "models", "query": "anything"}),
                &agent.ctx,
            )
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(value["models"].as_array().unwrap().is_empty(), "{value}");
        assert_eq!(value["result"], "no_reachable_models", "{value}");
        let note = value["note"]
            .as_str()
            .expect("a note explains the emptiness");
        assert!(note.contains("no reachable models"), "{note}");
    }

    /// Each `providers` row lists the other spellings that fold onto it, so a
    /// caller learns `opencode/…` must be written `zen://…`.
    #[tokio::test]
    async fn provider_rows_list_their_aliases() {
        let mut cfg = AgentConfig {
            model: r("zen://kimi-k2"),
            ..Default::default()
        };
        cfg.providers.insert(
            "anthropic".to_string(),
            ProviderConfig {
                base_url: "https://api.anthropic.com/v1".to_string(),
                api_key: Some("k".to_string()),
                model: Some("claude-opus-4-8".to_string()),
                remote: Some(true),
                ..Default::default()
            },
        );
        cfg.providers.insert(
            "plainbox".to_string(),
            ProviderConfig {
                base_url: "http://127.0.0.1:9/v1".to_string(),
                api_key: Some("k".to_string()),
                model: Some("plain-model".to_string()),
                remote: Some(true),
                ..Default::default()
            },
        );
        let agent = Agent::new(cfg).unwrap();
        let out = agent
            .tools
            .execute(
                "models",
                serde_json::json!({"mode": "providers"}),
                &agent.ctx,
            )
            .await
            .unwrap();
        let value = models_json(&out);
        let rows = value["providers"].as_array().expect("provider rows");

        let row = |name: &str| {
            rows.iter()
                .find(|r| r["provider"] == name)
                .unwrap_or_else(|| panic!("no `{name}` row: {value}"))
        };
        let zen = row("zen")["aliases"].as_array().expect("an aliases array");
        assert!(zen.iter().any(|a| a == "opencode"), "{zen:?}");
        assert!(zen.iter().any(|a| a == "opencode-zen"), "{zen:?}");
        let claude = row("claude")["aliases"]
            .as_array()
            .expect("an aliases array");
        assert!(claude.iter().any(|a| a == "anthropic"), "{claude:?}");
        // A provider with no aliases carries an empty array, never a missing field.
        let plain = row("plainbox")["aliases"]
            .as_array()
            .expect("an aliases array");
        assert!(plain.is_empty(), "{plain:?}");
    }

    /// The row cap: `models` answers with at most [`MODELS_ROW_CAP`] rows and says how
    /// many it left out, rather than growing without bound as a provider's catalog does.
    #[test]
    fn the_row_cap_takes_a_fair_sample_and_says_what_it_left_out() {
        use super::{
            AvailableModel,
            MODELS_ROW_CAP,
            ModelSource,
            take_fair,
            truncation_warning,
        };
        let row = |p: &str, i: usize| AvailableModel {
            provider: p.to_string(),
            model: format!("{p}-m{i:03}"),
            label: format!("{p} m{i}"),
            source: ModelSource::ModelsDev,
        };
        // Two providers, well over the cap, sorted by (provider, model) as the
        // selectors require.
        let mut rows: Vec<AvailableModel> = (0..80).map(|i| row("alpha", i)).collect();
        rows.extend((0..80).map(|i| row("zen", i)));

        let kept = take_fair(&rows, MODELS_ROW_CAP);
        assert_eq!(kept.len(), MODELS_ROW_CAP);
        let zen = kept.iter().filter(|m| m.provider == "zen").count();
        assert_eq!(
            zen,
            MODELS_ROW_CAP / 2,
            "the cap is spent evenly, not on whoever sorts first",
        );
        // Under the cap, nothing is touched.
        assert_eq!(take_fair(&rows[..10], MODELS_ROW_CAP).len(), 10);

        let warning = truncation_warning(rows.len() - MODELS_ROW_CAP);
        assert_eq!(warning["code"], "models_truncated");
        let message = warning["message"].as_str().unwrap();
        assert!(message.starts_with("110 more model row(s)"), "{message}");
        assert!(message.contains("narrow with `query`"), "{message}");
    }

    /// `default` is a placeholder, not a model, so it is never a row a caller could
    /// delegate to — and a session running on it is told it has no concrete default
    /// sub-agent model rather than being handed the placeholder as one.
    #[tokio::test]
    async fn the_placeholder_model_is_never_offered_as_a_row() {
        let agent = Agent::new(AgentConfig {
            model: r("local://default"),
            ..Default::default()
        })
        .unwrap();
        let out = agent
            .tools
            .execute("models", serde_json::json!({}), &agent.ctx)
            .await
            .unwrap();
        let value = models_json(&out);
        assert!(
            value["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning["code"] == "no_default_subagent_model")
        );

        // Every row of every provider, and none of them is the placeholder.
        let out = agent
            .tools
            .execute(
                "models",
                serde_json::json!({"mode": "providers"}),
                &agent.ctx,
            )
            .await
            .unwrap();
        let value = models_json(&out);
        // Whatever else is reachable here, the placeholder-only `local` provider is
        // never one of the rows offered.
        assert!(
            !value["providers"]
                .as_array()
                .expect("provider rows")
                .iter()
                .any(|row| row["provider"] == "local"),
            "the placeholder-only provider is not offered: {out}"
        );
        for row in value["providers"].as_array().expect("provider rows") {
            let provider = row["provider"].as_str().unwrap();
            let out = agent
                .tools
                .execute(
                    "models",
                    serde_json::json!({"mode": "models", "provider": provider}),
                    &agent.ctx,
                )
                .await
                .unwrap();
            let listed = models_json(&out);
            assert!(
                listed["models"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|row| row["model"] != "default"),
                "{provider}: {out}"
            );
        }
        // …and `local`, whose only "model" here IS the placeholder, lists nothing at
        // all rather than offering it — and says why the result is empty.
        let out = agent
            .tools
            .execute(
                "models",
                serde_json::json!({"mode": "models", "provider": "local"}),
                &agent.ctx,
            )
            .await
            .unwrap();
        let listed = models_json(&out);
        assert_eq!(listed["models"].as_array().unwrap().len(), 0, "{out}");
        // The empty result is explained rather than silent. Which explanation
        // applies depends on how much this session can reach — an empty
        // `HRDR_MODELS_PATH`-free sandbox has nothing at all, a pinned catalogue
        // may have rows elsewhere — so this asserts the contract (a `result` and
        // a `note`), and `an_empty_reachable_set_says_so` pins the empty branch.
        assert!(
            matches!(
                listed["result"].as_str(),
                Some("no_reachable_models" | "no_match")
            ),
            "{out}"
        );
        let note = listed["note"]
            .as_str()
            .expect("a note explains the emptiness");
        assert!(
            note.contains("no reachable models") || note.contains("No reachable model matches"),
            "{note}"
        );
    }

    /// Truncation must not delete whole providers off the end of the sorted list
    /// — a model told `zen` has no models would stop offering it. Every provider
    /// keeps its first row before any provider gets its second.
    #[test]
    fn truncation_drops_round_robin_and_keeps_every_provider() {
        use super::{
            AvailableModel,
            ModelSource,
            fit_models_to_budget,
        };
        let row = |p: &str, m: &str| AvailableModel {
            provider: p.to_string(),
            model: m.to_string(),
            label: m.to_string(),
            source: ModelSource::Configured,
        };
        // Sorted by (provider, model), as the caller guarantees.
        let rows = vec![
            row("alpha", "a1"),
            row("alpha", "a2"),
            row("alpha", "a3"),
            row("zen", "z1"),
            row("zen", "z2"),
        ];
        // The active pair only decides which row carries `current`; here, none.
        let full = fit_models_to_budget(&rows, usize::MAX, "alpha", "a1").unwrap();
        assert_eq!(full.1, 0, "a huge budget drops nothing");
        assert_eq!(full.0.len(), 5);
        assert_eq!(full.0[0]["current"], true, "the active row is flagged");

        // A budget big enough for ~2 rows must spend it on one row from EACH
        // provider, not two rows of `alpha`.
        let one_row_len = serde_json::to_string_pretty(&full.0[0]).unwrap().len();
        let (kept, dropped) =
            fit_models_to_budget(&rows, one_row_len * 2 + 1, "alpha", "a1").unwrap();
        assert_eq!(dropped, 3);
        let providers: Vec<&str> = kept
            .iter()
            .map(|v| v["provider"].as_str().unwrap())
            .collect();
        assert!(
            providers.contains(&"alpha") && providers.contains(&"zen"),
            "both providers survive a tight budget, got {providers:?}"
        );
    }

    /// A session spelled with an OpenAI OAuth alias (`codex://…`) reports the merged
    /// canonical provider `openai` in its envelope, and its rows name that same
    /// provider — never a raw alias the model could not feed back to a switch.
    ///
    /// ASSERTION CHANGED (provider merge): the `openai`/`chatgpt`/`codex` split is
    /// gone — every spelling folds onto `openai` on the way in — so the session's own
    /// name IS `openai`, and the rows say `openai` with it. The invariant this
    /// protects is unchanged: **the rows name the same provider as the envelope**, so
    /// what the model reads back is a provider that exists. (Keyed, so the agent is a
    /// stable API-key `openai`; the account-catalog path needs a live OAuth login and
    /// is unit-tested separately in `models::merge_chatgpt_choices`.)
    #[tokio::test]
    async fn models_names_the_merged_openai_provider_coherently() {
        let agent = Agent::new(AgentConfig {
            model: r("codex://gpt-5.5"),
            api_key: Some("k".to_string()),
            ..Default::default()
        })
        .unwrap();
        let out = agent
            .tools
            .execute(
                "models",
                serde_json::json!({"mode": "providers"}),
                &agent.ctx,
            )
            .await
            .unwrap();
        let value = models_json(&out);
        let session_provider = value["provider"].as_str().unwrap().to_string();
        assert_eq!(session_provider, "openai", "the alias folded on the way in");
        let rows = value["providers"].as_array().unwrap();

        // No row names a raw OAuth alias — a name the model could not feed back to
        // `models`' own `provider` argument (or to a switch) is worse than no name.
        // This — with the `openai` fold above — is the merge-coherence property this
        // test guards, and it is deterministic.
        //
        // We deliberately do NOT assert the active model is present in the rows:
        // that depends on `available_models` reading the process-global models.dev
        // catalog cache (`load_cached`), which concurrent tests rewrite under the
        // leak-guard's high-parallelism run — making any such assertion flake on
        // CI while passing locally. The active-model-listing behavior is covered
        // hermetically by `available_models`' own unit tests.
        assert!(
            !rows.iter().any(|r| matches!(
                r["provider"].as_str(),
                Some("chatgpt" | "codex" | "openai-oauth")
            )),
            "no row names a raw alias, got {rows:?}"
        );
        // The name the `providers` row hands back is one `models` accepts: what the
        // drill-down offers as step 2 has to work as step 3's argument.
        assert!(
            rows.iter().any(|r| r["provider"] == "openai"),
            "got {rows:?}"
        );
        assert!(
            agent
                .tools
                .execute(
                    "models",
                    serde_json::json!({"mode": "models", "provider": "openai"}),
                    &agent.ctx,
                )
                .await
                .is_ok()
        );
    }

    /// A `models` row's `id` is the COUPLED identity — the one string `task` wants.
    ///
    /// The rows used to carry `provider` and `model` as separate fields, and the
    /// prompt told the agent to hand `task` both. `task` has no `provider` argument:
    /// the bare `model` resolved as `ModelSpec::ModelOnly` — that model id, on the
    /// PARENT's provider. Coupling the pair in the row leaves nothing to compose, and
    /// so nothing to compose wrong.
    #[tokio::test]
    async fn model_rows_carry_the_coupled_id_task_takes() {
        let agent = Agent::new(AgentConfig {
            model: r("openai://gpt-5"),
            ..Default::default()
        })
        .unwrap();
        let out = agent
            .tools
            .execute(
                "models",
                serde_json::json!({"mode": "models", "provider": "openai"}),
                &agent.ctx,
            )
            .await
            .unwrap();
        let value = models_json(&out);
        let rows = value["models"].as_array().expect("rows");
        assert!(!rows.is_empty(), "{out}");
        for row in rows {
            let id = row["id"].as_str().expect("every row carries an id");
            // It is a `provider://model` — and it parses back to exactly the pair the
            // row shows, so copying it into `task` moves the whole identity.
            let reference: ModelRef = id.parse().expect("the id is a ModelRef");
            assert_eq!(reference.provider().as_str(), row["provider"]);
            assert_eq!(reference.model(), row["model"]);
            // …and as a `task` argument it is a `Full` spec: the provider comes with it.
            assert!(matches!(
                id.parse::<ModelSpec>().unwrap(),
                ModelSpec::Full(_)
            ));
        }
    }
}
