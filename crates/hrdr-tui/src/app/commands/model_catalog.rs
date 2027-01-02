//! The `/model` picker's rows: provider, ChatGPT and ACP model lists and the
//! background loads that fill them.

use super::*;

impl super::App {
    /// Spawn an authenticated ChatGPT catalog load without blocking the UI. Only
    /// runs when a built-in ChatGPT login is set up. Captures the current
    /// generation; the result ([`TurnMsg::ModelCatalog`]) is applied only if the
    /// generation still matches when it lands.
    /// Whether the session is authenticated via ChatGPT/Codex OAuth: the
    /// built-in `openai` provider resolves to the `OAuth` auth-state (no
    /// resolvable key, an OpenAI OAuth credential in the store). This is what
    /// gates loading the ChatGPT account-model catalog. A custom
    /// `[providers.openai]` shadow is `Custom` and never reports `OAuth`.
    pub(super) fn on_chatgpt_oauth(&self) -> bool {
        self.cfg.resolve_provider("openai").is_some_and(|p| {
            // With plan use off the load still runs, to say so in the picker.
            matches!(
                hrdr_agent::provider_auth_state("openai", &p, None, None),
                hrdr_agent::ProviderAuthState::OAuth | hrdr_agent::ProviderAuthState::PlanUseOff
            )
        })
    }

    pub(super) fn spawn_model_catalog_load(&mut self, force: bool) {
        use hrdr_agent::{
            CHATGPT_CODEX_BASE_URL,
            CatalogSource,
            ResolvedProviderKind,
        };
        // Only when the session is on ChatGPT/Codex OAuth. Post-merge that is the
        // built-in `openai` provider resolving to the OAuth auth-state — no key,
        // an OpenAI OAuth credential present. `resolve_provider` is the pure
        // preset (never `ChatGptOAuth` now the two are one provider), so ask
        // `provider_auth_state`, which reads the stored OAuth credentials; a
        // custom `[providers.openai]` shadow is `Custom` and never reports
        // `OAuth`.
        if !self.on_chatgpt_oauth() {
            return;
        }
        self.model_loading = true;
        let generation = self.model_gen;
        let tx = self.tx.clone();
        // A signed-in plan account comes before the Codex login.
        if hrdr_agent::chatgpt_plan_signed_in() {
            tokio::spawn(async move {
                let r = hrdr_agent::chatgpt_plan_model_catalog(force).await;
                let msg = TurnMsg::ModelCatalog {
                    generation,
                    models: r.models,
                    source: r.source,
                    warning: r.warning,
                };
                let _ = tx.send(msg).await;
            });
            return;
        }
        tokio::spawn(async move {
            let access = hrdr_agent::coordinated_oauth_access(
                ResolvedProviderKind::ChatGptOAuth,
                CHATGPT_CODEX_BASE_URL,
            )
            .await;
            let msg = match access {
                Ok(access) => {
                    let r = hrdr_agent::chatgpt_model_catalog(&access, force).await;
                    TurnMsg::ModelCatalog {
                        generation,
                        models: r.models,
                        source: r.source,
                        warning: r.warning,
                    }
                }
                // Couldn't obtain a token (revoked/expired refresh, no creds):
                // leave the cached rows in place, but SAY so. The picker opened
                // because credentials looked present, so a silent empty result
                // reads as "you have no models" instead of "you are signed out".
                // The error itself is not shown — it can name the credential
                // store.
                Err(_) => TurnMsg::ModelCatalog {
                    generation,
                    models: Vec::new(),
                    source: CatalogSource::BuiltInFallback,
                    warning: Some(
                        "⚠ ChatGPT credentials could not be refreshed — run /login. \
                         Showing built-in ChatGPT models."
                            .to_string(),
                    ),
                },
            };
            let _ = tx.send(msg).await;
        });
    }

    /// Apply a finished catalog load. Drops a stale generation (picker closed /
    /// reopened / provider changed since the load began); otherwise merges the
    /// entitled rows into the open picker, preserving the filter + selection.
    pub(in crate::app) fn apply_catalog_result(
        &mut self,
        generation: u64,
        models: Vec<hrdr_agent::ChatGptModel>,
        source: hrdr_agent::CatalogSource,
        warning: Option<String>,
    ) {
        if generation != self.model_gen {
            return; // stale — a newer picker/provider superseded this load.
        }
        self.model_loading = false;
        // Surface the warning BEFORE the empty-rows check: a failed token refresh
        // returns no rows, and that is precisely the case the user needs told
        // about — the picker only opened because credentials looked present, so
        // silence reads as "you have no models" rather than "you are signed out".
        if let Some(w) = warning {
            self.system(w);
        }
        if models.is_empty() {
            return; // token/refresh failed — keep the cached rows.
        }
        self.model_source = Some(source);
        self.model_chatgpt = models;
        self.rebuild_model_selector_choices();
    }

    /// Collect all ACP server specs relevant to the open `/model` picker: when
    /// filtered to a single provider, return ONLY that provider's ACP spec (if
    /// it is an ACP provider); otherwise return every configured or installed
    /// ACP preset.
    fn picker_acp_specs(&self) -> Vec<hrdr_agent::acp::AcpServerSpec> {
        if let Some(filter) = &self.model_filter_provider {
            return self
                .cfg
                .resolve_acp_provider(filter.as_str())
                .into_iter()
                .collect();
        }
        self.cfg.acp_server_specs()
    }

    /// Build the `/model` selector's choice list from the sync catalog, any
    /// loaded ChatGPT models, and any cached ACP models, applying the optional
    /// single-provider filter.
    pub(super) fn build_model_choices(&self) -> Vec<hrdr_agent::ModelChoice> {
        let active = self
            .model_filter_provider
            .as_ref()
            .map(hrdr_agent::ProviderName::as_str)
            .unwrap_or_else(|| self.state().model.provider().as_str());
        let usage = hrdr_agent::load_model_usage();
        let mut choices = hrdr_agent::model_choices(&self.cfg, Some(active));
        if !self.model_chatgpt.is_empty() {
            choices = hrdr_agent::merge_chatgpt_choices(choices, &self.model_chatgpt, &usage);
        }
        let discovered: Vec<(String, Vec<hrdr_agent::acp::AcpModelInfo>)> = self
            .picker_acp_specs()
            .into_iter()
            .filter_map(|spec| {
                self.acp_model_cache
                    .get(&spec)
                    .filter(|models| !models.is_empty())
                    .map(|models| (spec.name, models.clone()))
            })
            .collect();
        if !discovered.is_empty() {
            choices = hrdr_agent::merge_acp_choices(choices, &discovered, &usage);
        }
        if let Some(filter) = &self.model_filter_provider {
            choices.retain(|c| hrdr_agent::ProviderName::new(&c.provider) == *filter);
        }
        choices
    }

    /// Refresh stale or missing provider model lists in the background without
    /// re-reading the models.dev catalog; the open picker rebuilds when it lands.
    pub(super) fn spawn_provider_models_refresh(&self) {
        let cfg = self.cfg.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            hrdr_agent::refresh_providers(&cfg).await;
            let _ = tx.send(TurnMsg::ProviderModelsRefreshed).await;
        });
    }

    /// Force-refresh one provider's model list in the background (login / key
    /// replacement), signalling the open picker to rebuild when it lands. A
    /// login that also opens the picker may briefly overlap the picker's stale
    /// refresh pass; both are idempotent and write the cache atomically.
    pub(super) fn spawn_provider_models_refresh_for(&self, provider: &str) {
        let cfg = self.cfg.clone();
        let provider = provider.to_string();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            hrdr_agent::refresh_provider(&cfg, &provider).await;
            let _ = tx.send(TurnMsg::ProviderModelsRefreshed).await;
        });
    }

    /// Refresh the open `/model` selector's rows from the current caches,
    /// preserving the filter and highlighted row.
    pub(in crate::app) fn rebuild_model_selector_choices(&mut self) {
        if self.model_selector.is_none() {
            return;
        }
        let merged = self.build_model_choices();
        if let Some(sel) = &mut self.model_selector {
            sel.replace_model_choices(merged);
        }
    }

    /// Probe any uncached ACP providers asynchronously without blocking the UI.
    /// Discovered models are cached in memory per [`hrdr_agent::acp::AcpServerSpec`]
    /// for the session so reopening `/model` is instant. A failed probe is
    /// reported but not cached, leaving the provider eligible for a retry when
    /// `/model` reopens. Concurrent probe subprocesses are bounded to avoid
    /// spawning too many ACP binaries at once.
    pub(super) fn spawn_acp_model_probe(&mut self) {
        const ACP_PROBE_CONCURRENCY: usize = 4;

        let specs: Vec<hrdr_agent::acp::AcpServerSpec> = self
            .picker_acp_specs()
            .into_iter()
            .filter(|spec| !self.acp_model_cache.contains_key(spec))
            .collect();
        if specs.is_empty() {
            self.acp_model_loading = false;
            return;
        }
        self.acp_model_loading = true;
        let generation = self.model_gen;
        let cwd = self.tools_cwd();
        // The pane's sandbox is the agent's real mode; the config's effective mode
        // is the session's before the first pane sync. In jail no probe runs and
        // nothing is cached: the ACP server cannot run there, and caching an empty
        // catalog would hide the ACP models from an unjailed session sharing this
        // process until a config reload or restart.
        let pane_sandbox = self.panes.active_pane().sandbox;
        if self.active_pane_jailed() {
            self.acp_model_loading = false;
            return;
        }
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(ACP_PROBE_CONCURRENCY));
            let mut set = tokio::task::JoinSet::new();
            for spec in specs {
                let cwd = cwd.clone();
                let semaphore = std::sync::Arc::clone(&semaphore);
                set.spawn(async move {
                    let _permit = semaphore.acquire_owned().await.ok();
                    let outcome = hrdr_agent::acp::probe_acp_models(
                        &spec,
                        &cwd,
                        pane_sandbox,
                        hrdr_agent::acp::DEFAULT_ACP_PROBE_TIMEOUT,
                    )
                    .await;
                    (spec, outcome.map(|result| result.available_models))
                });
            }
            let mut discovered = Vec::new();
            let mut failures = Vec::new();
            while let Some(joined) = set.join_next().await {
                match joined {
                    Ok((spec, Ok(models))) => discovered.push((spec, models)),
                    Ok((spec, Err(err))) => failures.push(format!("{}: {err}", spec.name)),
                    Err(err) => failures.push(format!("probe task failed: {err}")),
                }
            }
            let warning = (!failures.is_empty()).then(|| {
                format!(
                    "⚠ ACP model probe failed for {} — reopen /model to retry.",
                    failures.join("; ")
                )
            });
            let _ = tx
                .send(TurnMsg::AcpModelCatalog {
                    generation,
                    discovered,
                    warning,
                })
                .await;
        });
    }

    /// Apply a finished ACP model probe: cache the successful results per spec
    /// for the session, and if the picker generation still matches, surface any
    /// failure warning and merge the discovered rows into the open selector.
    /// Failed probes are never cached, so the provider is retried on reopen.
    pub(in crate::app) fn apply_acp_catalog_result(
        &mut self,
        generation: u64,
        discovered: Vec<(
            hrdr_agent::acp::AcpServerSpec,
            Vec<hrdr_agent::acp::AcpModelInfo>,
        )>,
        warning: Option<String>,
    ) {
        for (spec, models) in discovered {
            self.acp_model_cache.insert(spec, models);
        }
        if generation != self.model_gen {
            return;
        }
        self.acp_model_loading = false;
        if let Some(w) = warning {
            self.system(w);
        }
        self.rebuild_model_selector_choices();
    }
}

#[cfg(test)]
mod acp_picker_tests {
    use super::*;
    use hrdr_app::CommandHost;
    use std::time::Duration;
    use tokio::io::{
        AsyncBufReadExt,
        AsyncWriteExt,
        BufReader,
        duplex,
    };

    /// Fake ACP server that fails its first start (exits non-zero after writing
    /// `sys.argv[1]`) and answers `initialize` + `session/new` with one model on
    /// every later start.
    const ACP_RETRY_PROBE: &str = r#"
import json, pathlib, sys
state = pathlib.Path(sys.argv[1])
if not state.exists():
    state.write_text("failed")
    sys.exit(1)
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    m = json.loads(line)
    i = m.get("id")
    method = m.get("method")
    if method == "initialize":
        r = {"jsonrpc": "2.0", "id": i, "result": {
            "protocolVersion": 1,
            "agentCapabilities": {},
            "agentInfo": {"name": "retry-acp", "version": "0"},
        }}
    elif method == "session/new":
        r = {"jsonrpc": "2.0", "id": i, "result": {
            "sessionId": "sess-retry",
            "models": {
                "currentModelId": "retry-model",
                "availableModels": [
                    {"modelId": "retry-model", "name": "Retry Model"}
                ],
            },
        }}
    elif i is None:
        continue
    else:
        r = {"jsonrpc": "2.0", "id": i, "error": {"code": -32601, "message": "not found"}}
    sys.stdout.write(json.dumps(r) + "\n")
    sys.stdout.flush()
"#;

    async fn await_acp_probe_message(app: &mut App) -> TurnMsg {
        let rx = app
            .rx
            .as_mut()
            .expect("the test app owns the event receiver");
        let msg = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match rx.recv().await {
                    Some(msg @ TurnMsg::AcpModelCatalog { .. }) => return Some(msg),
                    Some(_) => continue,
                    None => return None,
                }
            }
        })
        .await
        .expect("the ACP probe message arrives within 15s");
        msg.expect("the event channel stayed open")
    }

    /// Dynamic ACP model discovery populates the `/model` picker from a fake
    /// in-memory ACP server (`probe_acp_client` over `tokio::io::duplex`, no
    /// real external binary spawned) and caches the discovered models per
    /// `AcpServerSpec` so reopening `/model` is instant.
    #[tokio::test]
    async fn acp_model_discovery_populates_model_picker_and_caches_per_spec() {
        // 1. Run a real ACP `initialize` + `session/new` probe against an
        //    in-memory fake server to produce authentic `AcpModelInfo` rows.
        let (c2s_client, c2s_server) = duplex(16 * 1024);
        let (s2c_server, s2c_client) = duplex(16 * 1024);
        let client = hrdr_agent::acp::AcpClient::from_io(BufReader::new(s2c_client), c2s_client);

        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(c2s_server);
            let mut writer = s2c_server;
            let mut line = String::new();

            // initialize
            reader.read_line(&mut line).await.unwrap();
            let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentInfo": { "name": "fake-agy", "version": "1.0.0" }
                }
            });
            writer
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();

            // session/new
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "sessionId": "sess-1",
                    "models": {
                        "currentModelId": "gemini-4-neon-high",
                        "availableModels": [
                            {
                                "modelId": "gemini-4-neon-high",
                                "name": "Gemini 4 Neon (High)"
                            },
                            {
                                "modelId": "claude-sonnet-4",
                                "name": "Claude Sonnet 4"
                            }
                        ]
                    }
                }
            });
            writer
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();
        });

        let cwd = tempfile::tempdir().unwrap();
        let spec = hrdr_agent::acp::builtin_acp_preset("agy").expect("agy preset");
        let probe =
            hrdr_agent::acp::probe_acp_client(&client, &spec, cwd.path(), Duration::from_secs(5))
                .await
                .expect("fake ACP probe succeeds");
        server.await.unwrap();
        client.shutdown().await;

        // 2. Configure an ACP provider on `App` (using a non-existent command
        //    so even if anything ever spawned it, it would fail harmlessly).
        let mut config = hrdr_agent::AgentConfig {
            cwd: cwd.path().to_path_buf(),
            ..Default::default()
        };
        config.providers.insert(
            "agy".to_string(),
            hrdr_agent::ProviderConfig {
                kind: Some(hrdr_agent::ProviderProtocol::Acp),
                command: Some("nonexistent-fake-agy-binary".to_string()),
                args: vec!["acp".to_string()],
                ..Default::default()
            },
        );
        let spec = config
            .resolve_acp_provider("agy")
            .expect("configured agy ACP spec resolves");

        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        let mut app = App::new(config, ui, "").expect("App::new succeeds");

        // Open the `/model` selector directly (bump generation without spawning
        // the nonexistent binary, then deliver the probed models).
        app.model_gen = app.model_gen.wrapping_add(1);
        let generation = app.model_gen;
        app.model_selector = Some(super::model_selector(app.build_model_choices()));
        app.acp_model_loading = true;

        app.apply_acp_catalog_result(
            generation,
            vec![(spec.clone(), probe.available_models)],
            None,
        );
        assert!(!app.acp_model_loading);

        let sel = app.model_selector.as_ref().expect("model selector open");
        let labels: Vec<&str> = sel.rows().map(|c| c.model_label.as_str()).collect();
        assert!(
            labels.contains(&"agy://gemini-4-neon-high — Gemini 4 Neon (High)"),
            "expected formatted ACP model label, got {labels:?}"
        );
        assert!(
            labels.contains(&"agy://claude-sonnet-4 — Claude Sonnet 4"),
            "expected second ACP model label, got {labels:?}"
        );

        // 3. Reopening `/model` uses the session cache immediately without
        //    re-probing (`acp_model_loading` stays false).
        app.close_model_selector();
        {
            let mut host = TuiHost {
                app: &mut app,
                from_hub: false,
                hub_error: None,
            };
            host.begin_model_selector();
        }
        assert!(
            !app.acp_model_loading,
            "cached ACP spec must not re-spawn a probe on reopen"
        );
        let sel = app
            .model_selector
            .as_ref()
            .expect("model selector reopened from cache");
        let cached_labels: Vec<&str> = sel.rows().map(|c| c.model_label.as_str()).collect();
        assert!(
            cached_labels.contains(&"agy://gemini-4-neon-high — Gemini 4 Neon (High)"),
            "cached ACP models appear immediately on reopen: {cached_labels:?}"
        );
        assert!(app.acp_model_cache.contains_key(&spec));
    }

    /// Concurrent ChatGPT and ACP async catalog loads compose cleanly in BOTH
    /// arrival orders without clobbering each other's rows.
    #[tokio::test]
    async fn chatgpt_and_acp_catalog_results_compose_in_both_orders() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = hrdr_agent::AgentConfig {
            cwd: cwd.path().to_path_buf(),
            ..Default::default()
        };
        config.providers.insert(
            "agy".to_string(),
            hrdr_agent::ProviderConfig {
                kind: Some(hrdr_agent::ProviderProtocol::Acp),
                command: Some("nonexistent-fake-agy-binary".to_string()),
                args: vec!["acp".to_string()],
                ..Default::default()
            },
        );
        let spec = config.resolve_acp_provider("agy").unwrap();
        let acp_models = vec![hrdr_agent::acp::AcpModelInfo {
            model_id: "gemini-4-neon-high".to_string(),
            name: "Gemini 4 Neon (High)".to_string(),
            description: None,
        }];
        let chatgpt_models = vec![hrdr_agent::ChatGptModel {
            slug: "gpt-5.5".to_string(),
            label: "GPT-5.5".to_string(),
            context_window: Some(272_000),
            picker_visible: true,
            ..Default::default()
        }];

        for acp_first in [true, false] {
            let ui = hrdr_app::UiConfig {
                auto_resume: false,
                ..Default::default()
            };
            let mut app = App::new(config.clone(), ui, "").expect("App::new succeeds");
            app.model_gen = app.model_gen.wrapping_add(1);
            let generation = app.model_gen;
            app.model_selector = Some(super::model_selector(app.build_model_choices()));

            if acp_first {
                app.apply_acp_catalog_result(
                    generation,
                    vec![(spec.clone(), acp_models.clone())],
                    None,
                );
                app.apply_catalog_result(
                    generation,
                    chatgpt_models.clone(),
                    hrdr_agent::CatalogSource::Fresh,
                    None,
                );
            } else {
                app.apply_catalog_result(
                    generation,
                    chatgpt_models.clone(),
                    hrdr_agent::CatalogSource::Fresh,
                    None,
                );
                app.apply_acp_catalog_result(
                    generation,
                    vec![(spec.clone(), acp_models.clone())],
                    None,
                );
            }

            let sel = app.model_selector.as_ref().expect("selector stays open");
            let pairs: Vec<(&str, &str)> = sel
                .rows()
                .map(|c| (c.provider.as_str(), c.model.as_str()))
                .collect();
            assert!(
                pairs.contains(&("agy", "gemini-4-neon-high")),
                "acp_first={acp_first}: ACP model must survive, got {pairs:?}"
            );
            assert!(
                pairs.contains(&("openai", "gpt-5.5")),
                "acp_first={acp_first}: ChatGPT model must survive, got {pairs:?}"
            );
        }
    }

    /// Opening the single-provider picker for a non-ACP provider (e.g. `local`)
    /// must NOT probe unrelated configured ACP providers or set
    /// `acp_model_loading`.
    #[tokio::test]
    async fn single_provider_picker_for_non_acp_does_not_probe_acp() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = hrdr_agent::AgentConfig {
            cwd: cwd.path().to_path_buf(),
            ..Default::default()
        };
        config.providers.insert(
            "agy".to_string(),
            hrdr_agent::ProviderConfig {
                kind: Some(hrdr_agent::ProviderProtocol::Acp),
                command: Some("nonexistent-fake-agy-binary".to_string()),
                args: vec!["acp".to_string()],
                ..Default::default()
            },
        );
        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        let mut app = App::new(config, ui, "").expect("App::new succeeds");
        {
            let mut host = TuiHost {
                app: &mut app,
                from_hub: false,
                hub_error: None,
            };
            host.begin_model_selector_for("local");
        }
        assert!(app.model_selector.is_some(), "local picker opened");
        assert!(
            !app.acp_model_loading,
            "filtering to non-ACP provider `local` must not trigger ACP probing"
        );
        assert!(
            app.picker_acp_specs().is_empty(),
            "picker_acp_specs returns nothing when filtered to a non-ACP provider"
        );
    }

    /// A failed ACP probe is reported but not cached as an empty list, so
    /// reopening `/model` probes the provider again and its models appear.
    #[tokio::test]
    async fn a_failed_acp_model_probe_is_not_cached_and_reopen_retries() {
        let Some(py) = hrdr_test_support::probe_python() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("retry_probe.py");
        std::fs::write(&script, ACP_RETRY_PROBE).unwrap();
        let state = dir.path().join("state");
        let mut config = hrdr_agent::AgentConfig {
            cwd: dir.path().to_path_buf(),
            ..Default::default()
        };
        config.providers.insert(
            "agy".to_string(),
            hrdr_agent::ProviderConfig {
                kind: Some(hrdr_agent::ProviderProtocol::Acp),
                command: Some(py.to_string()),
                args: vec![
                    "-u".to_string(),
                    script.display().to_string(),
                    state.display().to_string(),
                ],
                ..Default::default()
            },
        );
        let spec = config
            .resolve_acp_provider("agy")
            .expect("configured agy ACP spec resolves");
        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        let mut app = App::new(config, ui, "").expect("App::new succeeds");

        {
            let mut host = TuiHost {
                app: &mut app,
                from_hub: false,
                hub_error: None,
            };
            host.begin_model_selector_for("agy");
        }
        let msg = await_acp_probe_message(&mut app).await;
        app.on_turn_msg(msg);
        assert!(
            !app.acp_model_cache.contains_key(&spec),
            "a failed probe must not be cached as an empty model list"
        );
        assert!(
            !app.acp_model_loading,
            "the in-flight state clears after a failed probe"
        );
        let toast = app.toasts.last_body().unwrap_or_default();
        assert!(
            toast.contains("ACP model probe failed"),
            "the failed probe is surfaced: {toast}"
        );

        app.close_model_selector();
        {
            let mut host = TuiHost {
                app: &mut app,
                from_hub: false,
                hub_error: None,
            };
            host.begin_model_selector_for("agy");
        }
        let msg = await_acp_probe_message(&mut app).await;
        app.on_turn_msg(msg);
        let models = app
            .acp_model_cache
            .get(&spec)
            .expect("the retried probe caches its models");
        assert_eq!(
            models.len(),
            1,
            "retried probe caches one model: {models:?}"
        );
        assert_eq!(models[0].model_id, "retry-model");
        let sel = app.model_selector.as_ref().expect("picker stays open");
        assert!(
            sel.rows()
                .any(|c| c.provider == "agy" && c.model == "retry-model"),
            "the retried probe populates the picker rows"
        );
    }
}

#[cfg(test)]
mod provider_refresh_tests {
    use super::*;
    use hrdr_app::CommandHost;
    use std::time::Duration;

    const PICKER_PROVIDER: &str = "pickerrefresh";

    fn provider_cache_file(provider: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(
            std::env::var_os("XDG_CACHE_HOME").expect("the test sandbox sets XDG_CACHE_HOME"),
        )
        .join("hrdr")
        .join("providers")
        .join(format!("{provider}.json"))
    }

    fn write_provider_cache(provider: &str, ids: &[&str]) {
        let path = provider_cache_file(provider);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec(ids).unwrap()).unwrap();
    }

    fn app_with_provider(provider: &str) -> (App, tempfile::TempDir) {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = hrdr_agent::AgentConfig {
            cwd: cwd.path().to_path_buf(),
            ..Default::default()
        };
        config.providers.insert(
            provider.to_string(),
            hrdr_agent::ProviderConfig {
                base_url: "http://127.0.0.1:1/v1".to_string(),
                ..Default::default()
            },
        );
        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        (App::new(config, ui, "").expect("App::new succeeds"), cwd)
    }

    async fn await_provider_refresh(app: &mut App) {
        let rx = app
            .rx
            .as_mut()
            .expect("the test app owns the event receiver");
        let refreshed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Some(TurnMsg::ProviderModelsRefreshed) => return true,
                    Some(_) => continue,
                    None => return false,
                }
            }
        })
        .await
        .expect("the refreshed message arrives");
        assert!(refreshed, "the event channel stayed open");
    }

    fn selector_rows(app: &App) -> Vec<(String, String)> {
        app.model_selector
            .as_ref()
            .expect("the model picker is open")
            .rows()
            .map(|c| (c.provider.clone(), c.model.clone()))
            .collect()
    }

    /// Opening `/model` queues a background provider-list refresh, and applying
    /// the landed message rebuilds the open picker's rows from the updated
    /// provider cache — for both the unfiltered and the provider-filtered entry
    /// points.
    #[tokio::test]
    async fn opening_the_model_picker_queues_a_refresh_and_rebuilds_its_rows() {
        let cache = provider_cache_file(PICKER_PROVIDER);
        for filtered in [false, true] {
            let _ = std::fs::remove_file(&cache);
            let (mut app, _cwd) = app_with_provider(PICKER_PROVIDER);
            {
                let mut host = TuiHost {
                    app: &mut app,
                    from_hub: false,
                    hub_error: None,
                };
                if filtered {
                    host.begin_model_selector_for(PICKER_PROVIDER);
                } else {
                    host.begin_model_selector();
                }
            }
            assert!(app.model_selector.is_some(), "the picker opened");
            assert!(
                !selector_rows(&app)
                    .iter()
                    .any(|(_, model)| model == "fresh-a"),
                "the new cache row is not visible before the refresh lands"
            );
            await_provider_refresh(&mut app).await;

            write_provider_cache(PICKER_PROVIDER, &["fresh-a", "fresh-b"]);
            app.on_turn_msg(TurnMsg::ProviderModelsRefreshed);

            let rows = selector_rows(&app);
            assert!(
                rows.contains(&(PICKER_PROVIDER.to_string(), "fresh-a".to_string())),
                "filtered={filtered}: refreshed row appears: {rows:?}"
            );
            assert!(
                rows.contains(&(PICKER_PROVIDER.to_string(), "fresh-b".to_string())),
                "filtered={filtered}: second refreshed row appears: {rows:?}"
            );
            if filtered {
                assert!(
                    rows.iter().all(|(provider, _)| provider == PICKER_PROVIDER),
                    "the provider filter is preserved on rebuild: {rows:?}"
                );
                assert_eq!(
                    app.model_filter_provider,
                    Some(hrdr_agent::ProviderName::new(PICKER_PROVIDER))
                );
            }
        }
        let _ = std::fs::remove_file(&cache);
    }

    /// A cold picker with no sync rows still queues the provider refresh before
    /// its early return; `begin_model_selector_for`'s empty-choice fallback does
    /// too.
    #[tokio::test]
    async fn empty_model_choices_still_queue_a_provider_refresh() {
        let (mut app, _cwd) = app_with_provider("pickerrefreshcold");
        {
            let mut host = TuiHost {
                app: &mut app,
                from_hub: false,
                hub_error: None,
            };
            host.open_model_selector(Vec::new(), false, false);
        }
        assert!(
            app.model_selector.is_none(),
            "the picker stays closed without sync rows"
        );
        let toast = app.toasts.last_body().unwrap_or_default();
        assert!(
            toast.contains("refreshing provider model lists"),
            "the empty-list message says the refresh is queued: {toast}"
        );
        await_provider_refresh(&mut app).await;

        let (mut app, _cwd) = app_with_provider("pickerrefreshcold");
        {
            let mut host = TuiHost {
                app: &mut app,
                from_hub: false,
                hub_error: None,
            };
            host.begin_model_selector_for("no-such-provider");
        }
        assert!(
            app.model_selector.is_some(),
            "the filtered empty choice falls back to the unfiltered picker"
        );
        await_provider_refresh(&mut app).await;
    }
}
