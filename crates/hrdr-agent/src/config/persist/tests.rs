use super::*;

use crate::model_ref::spec;

#[cfg(test)]
mod persistence_tests {
    use super::*;

    #[test]
    fn config_diagnostic_path_style_preserves_parse_reasons() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(r"diagnostics\config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for (setting, style) in [
            ("unix_style_paths = true\n", true),
            ("unix_style_paths = false\n", false),
            ("", true),
            ("unix_style_paths = 'false'\n", true),
            ("unix_style_paths = false\nbroken = [\n", true),
        ] {
            let text = format!("{setting}max_tokens = 'C:\\reason\\unchanged'\n");
            std::fs::write(&path, &text).unwrap();
            let reason = toml::from_str::<FileConfig>(&text)
                .err()
                .unwrap()
                .to_string();
            assert_eq!(
                config_file_errors(&path),
                vec![format!(
                    "{}: could not parse config file: {reason}",
                    hrdr_tools::display_path(&path, style)
                )],
                "{text}"
            );
        }
    }

    #[test]
    fn config_diagnostic_path_style_aliases_and_raw_roots() {
        let path = std::path::Path::new(r"C:\config\config.toml");
        for (setting, style) in [
            ("unix_style_paths = true\n", true),
            ("unix_style_paths = false\n", false),
            ("", true),
            ("unix_style_paths = 'false'\n", true),
        ] {
            let text = format!("{setting}[providers.claude]\n[providers.anthropic]\n");
            let error = provider_alias_collision_error(&text, path).unwrap();
            assert!(error.starts_with(&format!(
                "hrdr: {} defines the same provider twice.",
                hrdr_tools::display_path(path, style)
            )));
            assert!(
                error.contains("[providers.anthropic] and [providers.claude] are both `claude`")
            );
        }
        assert!(
            provider_alias_collision_error("unix_style_paths = false\nbroken = [", path).is_none()
        );
        for style in [true, false] {
            let root = r"relative\root";
            let fc = FileConfig {
                sandbox_writable_roots: vec![
                    root.into(),
                    std::env::current_dir()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                ],
                ..Default::default()
            };
            let label = hrdr_tools::display_path(std::path::Path::new(root), style);
            assert_eq!(
                fc.validate(style),
                vec![format!(
                    "sandbox_writable_roots entries must be absolute paths: {label:?}"
                )]
            );
            assert_eq!(fc.sandbox_writable_roots[0], root);
        }
    }

    #[test]
    fn config_mutation_path_style_create_failure() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("blocked");
        std::fs::write(&parent, b"not a directory").unwrap();
        let path = parent.join("config.toml");
        let reason = std::fs::create_dir_all(&parent).unwrap_err().to_string();
        let doc = toml_edit::DocumentMut::default();
        for style in [true, false] {
            for err in [
                persist_setting_at(
                    &path,
                    "theme",
                    ConfigValue::Str(r"C:\value\unchanged"),
                    style,
                )
                .unwrap_err(),
                remove_setting_at(&path, "theme", style).unwrap_err(),
                write_config_doc(&path, &doc, style).unwrap_err(),
            ] {
                assert_eq!(
                    format!("{err:#}"),
                    format!(
                        "creating {}: {reason}",
                        hrdr_tools::display_path(&parent, style)
                    )
                );
            }
            assert_eq!(std::fs::read(&parent).unwrap(), b"not a directory");
        }
    }

    #[test]
    fn config_mutation_path_style_read_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let bytes = b"\xffC:\\reason\\unchanged";
        std::fs::write(&path, bytes).unwrap();
        let reason = std::fs::read_to_string(&path).unwrap_err().to_string();
        for style in [true, false] {
            for err in [
                persist_setting_at(&path, "theme", ConfigValue::Str("dark"), style).unwrap_err(),
                remove_setting_at(&path, "theme", style).unwrap_err(),
            ] {
                assert_eq!(
                    format!("{err:#}"),
                    format!(
                        "reading config file {}: {reason}",
                        hrdr_tools::display_path(&path, style)
                    )
                );
            }
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn config_mutation_path_style_write_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::create_dir(&path).unwrap();
        let marker = path.join("kept");
        std::fs::write(&marker, b"unchanged").unwrap();
        let reason = hrdr_llm::write_atomic(&path, b"theme = 'dark'")
            .unwrap_err()
            .to_string();
        let doc = "theme = 'C:\\value\\unchanged'".parse().unwrap();
        for style in [true, false] {
            let err = write_config_doc(&path, &doc, style).unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "writing {}: {reason}",
                    hrdr_tools::display_path(&path, style)
                )
            );
            assert_eq!(std::fs::read(&marker).unwrap(), b"unchanged");
        }
    }

    #[test]
    fn config_mutation_path_style_malformed_preserves_bytes_and_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let backup = hrdr_llm::sibling_with_suffix(&path, ".bak");
        let original = "theme = 'C:\\value\\unchanged'\nC:\\reason\\unchanged = =\n";
        let reason = original
            .parse::<toml_edit::DocumentMut>()
            .unwrap_err()
            .to_string();
        assert!(reason.contains(r"C:\reason\unchanged"));
        std::fs::write(&path, original).unwrap();
        for style in [true, false] {
            let expected = format!(
                "config file {} is not valid TOML: {reason} (a copy was saved to {}) — refusing to overwrite it; fix or remove the file and retry",
                hrdr_tools::display_path(&path, style),
                hrdr_tools::display_path(&backup, style)
            );
            for err in [
                persist_setting_at(&path, "theme", ConfigValue::Str("dark"), style).unwrap_err(),
                remove_setting_at(&path, "theme", style).unwrap_err(),
            ] {
                assert_eq!(err.to_string(), expected);
                assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
                assert_eq!(std::fs::read(&backup).unwrap(), original.as_bytes());
            }
        }
    }

    fn doc_of(path: &std::path::Path) -> toml_edit::DocumentMut {
        std::fs::read_to_string(path)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap()
    }

    /// The lost-update this finding is about: two writers doing an unsynchronized
    /// read-modify-write each keep their own snapshot, and the later rename drops
    /// the earlier writer's key. Under the lock every key survives.
    #[test]
    fn concurrent_writers_do_not_lose_each_others_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "existing = \"kept\"\n").unwrap();

        let keys = ["theme", "model", "provider", "effort", "todo_ttl", "temp"];
        std::thread::scope(|s| {
            for key in keys {
                let path = path.clone();
                s.spawn(move || {
                    persist_setting_at(&path, key, ConfigValue::Str(key), false).unwrap();
                });
            }
        });

        let doc = doc_of(&path);
        for key in keys {
            assert_eq!(
                doc.get(key).and_then(|v| v.as_str()),
                Some(key),
                "writer for '{key}' was lost; file:\n{}",
                std::fs::read_to_string(&path).unwrap()
            );
        }
        assert_eq!(doc["existing"].as_str(), Some("kept"));
    }

    /// A removal is serialized against a concurrent write the same way, and both
    /// effects survive.
    #[test]
    fn concurrent_write_and_remove_both_take_effect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "theme = \"old\"\nkeep = 1\n").unwrap();

        std::thread::scope(|s| {
            let p = path.clone();
            s.spawn(move || persist_setting_at(&p, "model", ConfigValue::Str("m"), false).unwrap());
            let p = path.clone();
            s.spawn(move || remove_setting_at(&p, "theme", false).unwrap());
        });

        let doc = doc_of(&path);
        assert_eq!(doc["model"].as_str(), Some("m"));
        assert!(doc.get("theme").is_none(), "removal was lost");
        assert_eq!(doc["keep"].as_integer(), Some(1));
    }

    /// Two writers must never build their new contents in the same scratch file
    /// (the old fixed `*.toml.tmp`), and a completed write leaves none behind.
    #[test]
    fn temp_paths_are_unique_and_cleaned_up() {
        let path = std::path::Path::new("/cfg/config.toml");
        let a = hrdr_llm::unique_sibling_path(path);
        let b = hrdr_llm::unique_sibling_path(path);
        assert_ne!(a, b, "concurrent writers must not share a temp path");
        assert_eq!(a.parent(), path.parent(), "temp must be a sibling");
        assert_ne!(a, path.with_extension("toml.tmp"), "no fixed temp name");

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("config.toml");
        persist_setting_at(&real, "theme", ConfigValue::Str("dark"), false).unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "config.toml")
            .collect();
        assert!(
            leftovers.is_empty(),
            "stray files after write: {leftovers:?}"
        );
    }

    /// A settings write must not widen a permission-tightened config: the doc is
    /// built in an owner-only temp (`0600` on unix) and renamed over the target,
    /// so the inode replacement never reverts a user's `chmod 600` back to the
    /// umask-default `0644` (the file can hold an inline `api_key`).
    #[cfg(unix)]
    #[test]
    fn persist_setting_writes_the_config_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        persist_setting_at(&path, "theme", ConfigValue::Str("dark"), false).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "a fresh config must be written 0600");
    }

    /// A malformed config is reported, not reset: the original bytes stay on
    /// disk and a `.bak` copy is left as a safety net.
    #[test]
    fn malformed_config_is_reported_and_left_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "theme = \"solarized\"\nthis is not = = toml\n";
        std::fs::write(&path, original).unwrap();

        let err = persist_setting_at(&path, "theme", ConfigValue::Str("dark"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not valid TOML"), "{err}");
        assert!(err.contains("refusing to overwrite"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original,
            "the malformed config must be left byte-for-byte intact"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config.toml.bak")).unwrap(),
            original,
            "a recoverable copy must be kept"
        );

        // A removal refuses the same way.
        assert!(remove_setting_at(&path, "theme", false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    /// The happy paths still work: a missing file is created, and an existing
    /// file keeps its comments and unrelated keys.
    #[test]
    fn persist_creates_and_preserves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        persist_setting_at(&path, "theme", ConfigValue::Str("dark"), false).unwrap();
        assert_eq!(doc_of(&path)["theme"].as_str(), Some("dark"));

        std::fs::write(&path, "# keep me\nother = true\ntheme = \"dark\"\n").unwrap();
        persist_setting_at(&path, "theme", ConfigValue::Str("light"), false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep me"), "{text}");
        assert!(text.contains("other = true"), "{text}");
        assert_eq!(doc_of(&path)["theme"].as_str(), Some("light"));

        remove_setting_at(&path, "theme", false).unwrap();
        assert!(doc_of(&path).get("theme").is_none());
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("# keep me")
        );
    }
}

// ---- apply_file ----

#[test]
fn apply_file_sets_all_fields() {
    let mut cfg = AgentConfig::default();
    cfg.apply_file(FileConfig {
        max_readonly_subagents: None,
        max_write_subagents: None,
        max_cost: Some(2.5),
        allow_unpriced: Some(true),
        api_key: Some("key123".to_string()),
        model: Some(spec("zen://gpt-4")),
        temperature: Some(0.5),
        context_window: Some(8192),
        max_tokens: Some(16_000),
        top_p: Some(0.9),
        seed: Some(42),
        stop: vec!["<END>".to_string()],
        stream_usage: Some(false),
        request_timeout: Some(30),
        stream_ttfb_timeout_secs: Some(45),
        stream_idle_timeout_secs: Some(20),
        goal_nudge_timeout_secs: Some(900),
        memory_nudge_timeout_secs: Some(901),
        idle_nudge_timeout_secs: Some(900),
        retention_session_compress_after: Some(111),
        retention_session_purge_after: Some(222),
        retention_subagent_compress_after: Some(333),
        retention_subagent_purge_after: Some(444),
        retention_sweep_start_after: Some(555),
        retention_sweep_idle_after: Some(666),
        retention_sweep_interval: Some(777),
        retention_purge_named_sessions: Some(true),
        retention_keep_recent: Some(42),
        prompt_cache_ttl: Some("1h".to_string()),
        subagents: Some(false),
        memory: Some(false),
        session_messaging: Some(false),
        session_naming: Some("msg".to_string()),
        memory_dir: Some("/tmp/mem".to_string()),
        subagent_model: Some(spec("claude-sonnet-4-6")),
        subagent: vec![],
        effort: Some("high".to_string()),
        auto_compact: Some(true),
        compaction_reserved: Some(12_345),
        // Differs from the default (`true`) so this proves the field is
        // actually applied, not just left at its default.
        sandbox: Some(hrdr_tools::SandboxMode::Read),
        sandbox_writable_roots: vec!["/opt/cache".to_string()],
        providers: HashMap::new(),
        guardrails: vec![],
        hooks: vec![],
        tool_output: Some(ToolOutputConfig {
            max_lines: Some(500),
            max_bytes: Some(20_000),
        }),
        compaction_tail_turns: Some(4),
        preserve_recent_tokens: Some(12_000),
        mcp: vec![],
        prompt_cache: Some("on".to_string()),
        lsp: Some(LspFileConfig {
            wait_ms: None,
            // No `mode`: the legacy `enabled` alone, which must map to `on`.
            mode: None,
            // The shipped default is off, so a `true` here proves the file
            // value is applied rather than left at its default.
            enabled: Some(true),
            wait_secs: Some(500),
            idle_secs: Some(120),
            servers: vec![LspServerEntry {
                command: "zls".to_string(),
                args: vec![],
                extensions: vec!["zig".to_string()],
                initialization_options: None,
            }],
        }),
        // The frontend's keys, which this struct declares only so the
        // agent's `deny_unknown_fields` does not reject a display setting.
        // Nothing here reads them.
        ..Default::default()
    });
    assert_eq!(cfg.prompt_cache.as_deref(), Some("on"));
    assert_eq!(cfg.lsp, LspMode::On, "the legacy `enabled = true` is `on`");
    assert_eq!(cfg.lsp_idle_secs, 120);
    assert_eq!(cfg.session_naming, crate::SessionNaming::Msg);
    assert_eq!(cfg.lsp_wait_secs, Some(500));
    assert_eq!(cfg.lsp_servers.len(), 1);
    assert_eq!(cfg.lsp_servers[0].command, "zls");
    assert_eq!(cfg.tool_max_lines, 500);
    assert_eq!(cfg.tool_max_bytes, 20_000);
    assert_eq!(cfg.compaction_tail_turns, 4);
    assert_eq!(cfg.preserve_recent_tokens, 12_000);
    // No `base_url`: `FileConfig` has no field for one. The endpoint is derived
    // from the identity's provider, and only a `[providers.*]` table can name it.
    assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
    assert_eq!(cfg.api_key.as_deref(), Some("key123"));
    assert_eq!(cfg.temperature, Some(0.5));
    assert_eq!(cfg.context_window, Some(8192));
    assert_eq!(cfg.max_tokens, Some(16_000));
    assert_eq!(cfg.top_p, Some(0.9));
    assert_eq!(cfg.seed, Some(42));
    assert_eq!(cfg.stop, vec!["<END>".to_string()]);
    assert!(!cfg.stream_usage);
    assert_eq!(cfg.request_timeout, Some(30));
    assert_eq!(cfg.stream_ttfb_timeout_secs, Some(45));
    assert_eq!(cfg.stream_idle_timeout_secs, Some(20));
    assert_eq!(cfg.goal_nudge_timeout_secs, Some(900));
    assert_eq!(cfg.memory_nudge_timeout_secs, Some(901));
    assert_eq!(cfg.idle_nudge_timeout_secs, Some(900));
    assert_eq!(cfg.retention_session_compress_after, Some(111));
    assert_eq!(cfg.retention_session_purge_after, Some(222));
    assert_eq!(cfg.retention_subagent_compress_after, Some(333));
    assert_eq!(cfg.retention_subagent_purge_after, Some(444));
    assert_eq!(cfg.retention_sweep_start_after, Some(555));
    assert_eq!(cfg.retention_sweep_idle_after, Some(666));
    assert_eq!(cfg.retention_sweep_interval, Some(777));
    assert!(cfg.retention_purge_named_sessions);
    assert_eq!(cfg.retention_keep_recent, 42);
    assert_eq!(cfg.prompt_cache_ttl.as_deref(), Some("1h"));
    assert_eq!(cfg.max_cost, Some(2.5));
    assert!(cfg.allow_unpriced);
    assert!(!cfg.subagents);
    assert!(!cfg.memory);
    assert!(!cfg.session_messaging);
    assert_eq!(
        cfg.memory_dir.as_deref(),
        Some(std::path::Path::new("/tmp/mem"))
    );
    assert_eq!(cfg.subagent_model, Some(spec("claude-sonnet-4-6")));
    assert_eq!(cfg.effort.as_deref(), Some("high"));
    assert!(cfg.auto_compact);
    assert_eq!(cfg.compaction_reserved, 12_345);
    assert_eq!(cfg.sandbox, hrdr_tools::SandboxMode::Read);
    assert_eq!(
        cfg.sandbox_writable_roots,
        vec![std::path::PathBuf::from("/opt/cache")]
    );
}

#[test]
fn stream_timeouts_persist_and_reload_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    for (ttfb, idle) in [(45_i64, 15_i64), (0, 0)] {
        persist_setting_at(
            &path,
            "stream_ttfb_timeout_secs",
            ConfigValue::Int(ttfb),
            true,
        )
        .unwrap();
        persist_setting_at(
            &path,
            "stream_idle_timeout_secs",
            ConfigValue::Int(idle),
            true,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(config_file_errors(&path).is_empty(), "{text}");
        let fc: FileConfig = toml::from_str(&text).unwrap();
        assert!(fc.validate(true).is_empty());
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        assert_eq!(cfg.stream_ttfb_timeout_secs, Some(ttfb as u64));
        assert_eq!(cfg.stream_idle_timeout_secs, Some(idle as u64));
    }
}

#[test]
fn guardrails_parse_from_config_toml() {
    let fc: FileConfig = toml::from_str(
        r#"
            model = "qwen3"

            [[guardrails]]
            pattern = "\\brm\\s+-rf\\b"
            message = "no recursive force-remove"

            [[guardrails]]
            pattern = "\\bnpm\\s+publish\\b"
            message = "publishing is manual"
            "#,
    )
    .unwrap();
    let mut cfg = AgentConfig::default();
    cfg.apply_file(fc);
    assert_eq!(cfg.guardrails.len(), 2);
    assert_eq!(cfg.guardrails[0].message, "no recursive force-remove");
    assert_eq!(cfg.guardrails[1].pattern, r"\bnpm\s+publish\b");
}

#[test]
fn hooks_parse_from_config_toml() {
    let fc: FileConfig = toml::from_str(
        r#"
            [[hooks]]
            on = "edit"
            glob = "*.rs"
            run = "cargo fmt -- {path}"

            [[hooks]]
            run = "prettier --write {path}"
            timeout_secs = 5000

            [[hooks]]
            event = "pre_tool"
            on = "bash"
            run = "./check-command.sh"
            "#,
    )
    .unwrap();
    let mut cfg = AgentConfig::default();
    cfg.apply_file(fc);
    assert_eq!(cfg.hooks.len(), 3);
    assert_eq!(cfg.hooks[0].on, "edit");
    assert_eq!(cfg.hooks[0].glob.as_deref(), Some("*.rs"));
    assert_eq!(cfg.hooks[0].event, None); // no event = post-edit file hook
    assert_eq!(cfg.hooks[1].on, "*"); // default: any file-mutating tool
    assert_eq!(cfg.hooks[1].timeout_secs, Some(5000));
    assert_eq!(cfg.hooks[2].event.as_deref(), Some("pre_tool"));
    assert_eq!(cfg.hooks[2].on, "bash");
}

#[test]
fn tool_output_parses_from_config_toml() {
    let fc: FileConfig = toml::from_str(
        r#"
            [tool_output]
            max_lines = 1000
            max_bytes = 32768
            "#,
    )
    .unwrap();
    let mut cfg = AgentConfig::default();
    cfg.apply_file(fc);
    assert_eq!(cfg.tool_max_lines, 1000);
    assert_eq!(cfg.tool_max_bytes, 32768);
    // A partial table leaves the unset field at its default.
    let partial: FileConfig = toml::from_str("[tool_output]\nmax_bytes = 100\n").unwrap();
    let mut cfg2 = AgentConfig::default();
    cfg2.apply_file(partial);
    assert_eq!(cfg2.tool_max_bytes, 100);
    assert_eq!(cfg2.tool_max_lines, hrdr_tools::DEFAULT_MAX_OUTPUT_LINES);
}

#[test]
fn mcp_parses_from_config_toml() {
    let fc: FileConfig = toml::from_str(
        r#"
            [[mcp]]
            name = "fs"
            command = "npx"
            args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]

            [[mcp]]
            name = "gh"
            command = "gh-mcp"
            disabled = true
            [mcp.env]
            GITHUB_TOKEN = "secret"

            [[mcp]]
            name = "remote"
            url = "https://example.com/mcp"
            [mcp.headers]
            Authorization = "Bearer xyz"

            [[mcp]]
            name = "legacy"
            url = "https://example.com/sse"
            transport = "sse"
            "#,
    )
    .unwrap();
    let mut cfg = AgentConfig::default();
    cfg.apply_file(fc);
    assert_eq!(cfg.mcp.len(), 4);
    // stdio server.
    assert_eq!(cfg.mcp[0].name, "fs");
    assert_eq!(cfg.mcp[0].command.as_deref(), Some("npx"));
    assert_eq!(cfg.mcp[0].args.len(), 3);
    assert!(cfg.mcp[0].url.is_none());
    assert!(!cfg.mcp[0].disabled);
    assert!(cfg.mcp[1].disabled);
    assert_eq!(
        cfg.mcp[1].env.get("GITHUB_TOKEN").map(String::as_str),
        Some("secret")
    );
    // HTTP (Streamable) server.
    assert_eq!(cfg.mcp[2].url.as_deref(), Some("https://example.com/mcp"));
    assert!(cfg.mcp[2].command.is_none());
    assert!(cfg.mcp[2].transport.is_none());
    assert_eq!(
        cfg.mcp[2].headers.get("Authorization").map(String::as_str),
        Some("Bearer xyz")
    );
    // Legacy HTTP+SSE server.
    assert_eq!(cfg.mcp[3].url.as_deref(), Some("https://example.com/sse"));
    assert_eq!(cfg.mcp[3].transport.as_deref(), Some("sse"));
}
