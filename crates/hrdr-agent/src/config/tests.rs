use super::*;

use crate::config::env::parse_env_model;
use crate::delegation::named_spec_ref;
use crate::model_ref::{
    r,
    spec,
};
use crate::resolve;

mod acp_presets;

#[cfg(test)]
mod sandbox_tests {
    use super::*;

    /// Confinement is on unless the user turns it off: an unconfigured session
    /// runs `write`, so writes outside the working directory are refused by
    /// default. `--sandbox none` / `sandbox = "none"` is the opt-out.
    #[test]
    fn agent_config_defaults_to_write_sandbox() {
        let cfg = AgentConfig::default();
        assert_eq!(cfg.sandbox, SandboxMode::Write);
        assert!(cfg.sandbox_writable_roots.is_empty());
        // …and a write-capable agent derives `write` from it, a read-only one
        // `read` — the two rows an unconfigured session can produce.
        assert_eq!(effective_sandbox(cfg.sandbox, false), SandboxMode::Write);
        assert_eq!(effective_sandbox(cfg.sandbox, true), SandboxMode::Read);
        // A `strict` session hands its read-only agents the strict mode, and
        // keeps every agent jailed — the write-capable main agent included —
        // with the effective mode alone deciding it.
        assert_eq!(
            effective_sandbox(SandboxMode::Jail, true),
            SandboxMode::Jail
        );
        assert_eq!(
            effective_sandbox(SandboxMode::Jail, false),
            SandboxMode::Jail
        );
        // `none`/`yolo` is the global opt-out and wins for every agent.
        assert_eq!(
            effective_sandbox(SandboxMode::None, true),
            SandboxMode::None
        );
        assert_eq!(
            effective_sandbox(SandboxMode::None, false),
            SandboxMode::None
        );
    }

    #[test]
    fn unix_style_paths_config() {
        let mut cfg = AgentConfig::default();
        assert!(cfg.unix_style_paths);
        let missing: FileConfig = toml::from_str("").unwrap();
        assert_eq!(missing.unix_style_paths, None);
        cfg.apply_file(missing);
        assert!(cfg.unix_style_paths);
        for value in [false, true] {
            let fc: FileConfig = toml::from_str(&format!("unix_style_paths = {value}")).unwrap();
            assert_eq!(fc.unix_style_paths, Some(value));
            cfg.apply_file(fc);
            assert_eq!(cfg.unix_style_paths, value);
            cfg.apply_file(toml::from_str("").unwrap());
            assert_eq!(cfg.unix_style_paths, value);
            assert_eq!(cfg.clone().unix_style_paths, value);
            assert_eq!(
                crate::delegation::subagent_base_config(&cfg).unix_style_paths,
                value
            );
        }
        for value in ["\"false\"", "1", "[]"] {
            assert!(toml::from_str::<FileConfig>(&format!("unix_style_paths = {value}")).is_err());
        }
    }

    /// The config-file key parses the three spellings, and a misspelling is a
    /// hard TOML error (file values are errors — see the module docs).
    #[test]
    fn sandbox_config_key_parses_and_bad_value_is_a_hard_error() {
        for (text, want) in [
            ("sandbox = \"write\"", SandboxMode::Write),
            ("sandbox = \"read\"", SandboxMode::Read),
            ("sandbox = \"none\"", SandboxMode::None),
        ] {
            let fc: FileConfig = toml::from_str(text).expect("a valid sandbox mode");
            assert_eq!(fc.sandbox, Some(want));
            // …and it layers onto the config.
            let mut cfg = AgentConfig::default();
            cfg.apply_file(fc);
            assert_eq!(cfg.sandbox, want);
        }

        // Unset leaves the default alone.
        let fc: FileConfig = toml::from_str("").unwrap();
        assert_eq!(fc.sandbox, None);
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        assert_eq!(cfg.sandbox, SandboxMode::Write, "the shipped default");

        // A misspelling never reaches the config: it fails to parse.
        let err = match toml::from_str::<FileConfig>("sandbox = \"wrote\"") {
            Ok(_) => panic!("a misspelled sandbox mode must be refused"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("wrote"), "{err}");

        // The extra writable roots come through as paths.
        let fc: FileConfig =
            toml::from_str("sandbox_writable_roots = [\"/home/me/.cargo\"]").unwrap();
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        assert_eq!(
            cfg.sandbox_writable_roots,
            vec![PathBuf::from("/home/me/.cargo")]
        );
    }

    /// `session_naming` walks the whole ladder in one pass: the shipped default,
    /// then config.toml (case-insensitive, trimmed), then
    /// `$HRDR_SESSION_NAMING` over the file. `validate` refuses an unknown file
    /// value; an unknown env value is a warning that keeps the current value.
    #[test]
    fn session_naming_config_file_and_env() {
        assert_eq!(AgentConfig::default().session_naming, SessionNaming::Cwd);

        for (text, want) in [
            ("session_naming = \"cwd\"", SessionNaming::Cwd),
            ("session_naming = \"msg\"", SessionNaming::Msg),
            ("session_naming = \" MSG \"", SessionNaming::Msg),
        ] {
            let fc: FileConfig = toml::from_str(text).expect("a valid naming policy");
            assert_eq!(fc.validate(true), Vec::<String>::new(), "{text}");
            let mut cfg = AgentConfig::default();
            cfg.apply_file(fc);
            assert_eq!(cfg.session_naming, want, "{text}");
        }

        // A file value is a deliberate statement: anything else is a hard error
        // naming both accepted spellings.
        let fc: FileConfig = toml::from_str("session_naming = \"first-line\"").unwrap();
        let errors = fc.validate(true);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("session_naming"), "{}", errors[0]);
        assert!(errors[0].contains("cwd"), "{}", errors[0]);
        assert!(errors[0].contains("msg"), "{}", errors[0]);

        // An unknown value that bypassed validation keeps the default.
        let mut cfg = AgentConfig::default();
        cfg.apply_file(FileConfig {
            session_naming: Some("bogus".to_string()),
            ..Default::default()
        });
        assert_eq!(cfg.session_naming, SessionNaming::Cwd);

        // The env override wins over the file, and garbage keeps its current value.
        let setter = ENV_SETTERS
            .iter()
            .find(|(n, _)| *n == "HRDR_SESSION_NAMING")
            .map(|(_, f)| *f)
            .expect("HRDR_SESSION_NAMING is wired into ENV_SETTERS");
        let mut cfg = AgentConfig::default();
        setter(&mut cfg, "msg").unwrap();
        assert_eq!(cfg.session_naming, SessionNaming::Msg);
        setter(&mut cfg, " CWD ").unwrap();
        assert_eq!(
            cfg.session_naming,
            SessionNaming::Cwd,
            "trimmed, case-insensitive"
        );
        // Leave a non-default value in place so "keeps the current value" can
        // fail: reverting to the default would otherwise look identical.
        setter(&mut cfg, "msg").unwrap();
        assert_eq!(cfg.session_naming, SessionNaming::Msg);
        let err = setter(&mut cfg, "directory").unwrap_err();
        assert!(err.contains("cwd"), "{err}");
        assert!(err.contains("msg"), "{err}");
        assert_eq!(
            cfg.session_naming,
            SessionNaming::Msg,
            "a bad env value keeps the current value"
        );
    }

    /// `$HRDR_SANDBOX` sets the mode; garbage is a warning that keeps the
    /// current value (env values are warnings, not errors).
    #[test]
    fn hrdr_sandbox_env_sets_mode_and_garbage_warns() {
        let setter = ENV_SETTERS
            .iter()
            .find(|(n, _)| *n == "HRDR_SANDBOX")
            .map(|(_, f)| *f)
            .expect("HRDR_SANDBOX is wired into ENV_SETTERS");

        let mut cfg = AgentConfig::default();
        setter(&mut cfg, "write").unwrap();
        assert_eq!(cfg.sandbox, SandboxMode::Write);
        setter(&mut cfg, " READ ").unwrap();
        assert_eq!(cfg.sandbox, SandboxMode::Read, "trimmed, case-insensitive");
        setter(&mut cfg, "none").unwrap();
        assert_eq!(cfg.sandbox, SandboxMode::None);
        setter(&mut cfg, "jail").unwrap();
        assert_eq!(cfg.sandbox, SandboxMode::Jail);
        // `yolo` and `off` are spellings of `none`, not modes of their own —
        // turning the sandbox off is one behavior, and it renders back as `none`.
        for spelling in ["yolo", "off", "YOLO"] {
            setter(&mut cfg, spelling).unwrap();
            assert_eq!(cfg.sandbox, SandboxMode::None, "{spelling}");
            assert_eq!(
                cfg.sandbox.as_str(),
                "none",
                "{spelling} renders canonically"
            );
        }

        setter(&mut cfg, "write").unwrap();
        let reason = setter(&mut cfg, "wrote").expect_err("garbage is reported");
        assert!(reason.contains("write, read, jail, or none"), "{reason}");
        assert_eq!(
            cfg.sandbox,
            SandboxMode::Write,
            "an unparseable value leaves the mode alone"
        );
    }

    /// A relative extra writable root cannot be matched against canonicalized
    /// paths, so the config file is refused rather than silently mis-scoped.
    ///
    /// The "valid" fixture has to be absolute *for the platform running the
    /// test*: `validate` asks [`std::path::Path::is_absolute`], and a config
    /// file is platform-local, so a drive-letter-less `/abs/ok` is correctly
    /// **not** absolute on Windows. Spelling it per-platform keeps the subject
    /// of the test the rejection of relative roots, not path syntax.
    #[cfg(windows)]
    const ABSOLUTE_ROOT: &str = r"C:\abs\ok";
    #[cfg(not(windows))]
    const ABSOLUTE_ROOT: &str = "/abs/ok";

    #[test]
    fn relative_sandbox_writable_roots_are_rejected() {
        let fc = FileConfig {
            sandbox_writable_roots: vec![
                ABSOLUTE_ROOT.to_string(),
                "relative/path".to_string(),
                "~/.cargo".to_string(),
            ],
            ..Default::default()
        };
        let errors = fc.validate(true);
        assert_eq!(errors.len(), 2, "{errors:?}");
        for entry in ["relative/path", "~/.cargo"] {
            assert!(
                errors.iter().any(|e| e
                    .contains("sandbox_writable_roots entries must be absolute paths")
                    && e.contains(entry)),
                "expected a diagnostic naming {entry}; got {errors:?}"
            );
        }

        // Absolute-only roots pass.
        let fc = FileConfig {
            sandbox_writable_roots: vec![ABSOLUTE_ROOT.to_string()],
            ..Default::default()
        };
        assert!(fc.validate(true).is_empty());
    }

    /// **A key nobody recognises is an error, not a shrug.** Serde ignores
    /// unknown fields by default, so a typo'd or stale key silently did nothing —
    /// the user's setting was simply absent, and the only clue was behaviour that
    /// did not match the file. Every table deserialized from the config now denies
    /// unknown fields, and the parse error names both the bad key and the
    /// alternatives.
    #[test]
    fn an_unknown_config_key_is_a_parse_error() {
        for (toml_text, bad_key) in [
            ("modle = \"claude://x\"\n", "modle"),
            ("[lsp]\nwiat_secs = 2\n", "wiat_secs"),
            (
                "[[hooks]]\nrun = \"x\"\nglob_pattern = \"*.rs\"\n",
                "glob_pattern",
            ),
            ("[tool_output]\nmax_line = 10\n", "max_line"),
        ] {
            let err = match toml::from_str::<FileConfig>(toml_text) {
                Err(e) => e.to_string(),
                Ok(_) => panic!("{bad_key} must be rejected"),
            };
            assert!(
                err.contains(bad_key),
                "the error names the offending key: {err}"
            );
        }

        // A valid file still parses — strictness must not reject what it documents.
        assert!(
            toml::from_str::<FileConfig>(
                "model = \"claude://x\"\n[lsp]\nwait_secs = 2\n[[hooks]]\nrun = \"fmt {path}\"\ntimeout_secs = 5\n",
            )
            .is_ok(),
            "documented keys must still parse"
        );
    }

    /// The millisecond spellings are *known* fields kept solely to reject them, so
    /// the message can do the division rather than leaving the user to notice their
    /// two-minute hook timeout had quietly become thirty seconds.
    #[test]
    fn the_millisecond_spellings_are_rejected_with_the_converted_value() {
        let fc: FileConfig =
            toml::from_str("[[hooks]]\nrun = \"x\"\ntimeout_ms = 120000\n").unwrap();
        let errors = fc.validate(true);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("hooks.timeout_ms"), "{}", errors[0]);
        assert!(
            errors[0].contains("timeout_secs = 120"),
            "the fix is the message: {}",
            errors[0]
        );

        let fc: FileConfig = toml::from_str("[lsp]\nwait_ms = 2000\n").unwrap();
        let errors = fc.validate(true);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("wait_secs = 2"), "{}", errors[0]);

        // Sub-second values still name a usable floor rather than `= 0`.
        let fc: FileConfig = toml::from_str("[lsp]\nwait_ms = 500\n").unwrap();
        assert!(
            fc.validate(true)[0].contains("wait_secs = 1"),
            "{:?}",
            fc.validate(true)
        );
    }

    /// The mode's spellings round-trip, trimmed and case-insensitively, and
    /// `is_enabled` is exactly "not off". `off` is the shipped default.
    #[test]
    fn lsp_mode_parses_and_round_trips() {
        assert_eq!(
            LspMode::default(),
            LspMode::Off,
            "the shipped default is off"
        );
        for mode in [LspMode::Off, LspMode::Auto, LspMode::On] {
            assert_eq!(LspMode::from_config(mode.as_str()), Some(mode));
            assert_eq!(
                LspMode::from_config(&format!(" {} ", mode.as_str().to_uppercase())),
                Some(mode)
            );
            assert_eq!(mode.is_enabled(), mode != LspMode::Off);
        }
        assert_eq!(LspMode::from_config("sometimes"), None);
        assert_eq!(LspMode::from_config(""), None);
    }

    /// `mode` (the new spelling) and `enabled` (the legacy one) are two ways to
    /// say the same half of the policy, so a pair that agrees is accepted and a
    /// pair that disagrees is refused with a message naming both — including
    /// `enabled = true` with `mode = "auto"`, since `enabled` only carries
    /// on/off.
    #[test]
    fn lsp_mode_and_the_legacy_enabled_must_agree() {
        let apply = |toml_text: &str| {
            let fc: FileConfig = toml::from_str(toml_text).unwrap();
            let errors = fc.validate(true);
            let mut cfg = AgentConfig::default();
            cfg.apply_file(fc);
            (errors, cfg)
        };

        for (text, mode) in [
            ("[lsp]\nmode = \"off\"\n", LspMode::Off),
            ("[lsp]\nmode = \"auto\"\n", LspMode::Auto),
            ("[lsp]\nmode = \"on\"\n", LspMode::On),
            ("[lsp]\nenabled = true\n", LspMode::On),
            ("[lsp]\nenabled = false\n", LspMode::Off),
            ("[lsp]\nmode = \"on\"\nenabled = true\n", LspMode::On),
            ("[lsp]\nmode = \"off\"\nenabled = false\n", LspMode::Off),
        ] {
            let (errors, cfg) = apply(text);
            assert!(errors.is_empty(), "{text}: {errors:?}");
            assert_eq!(cfg.lsp, mode, "{text}");
        }

        for text in [
            "[lsp]\nmode = \"auto\"\nenabled = true\n",
            "[lsp]\nmode = \"on\"\nenabled = false\n",
            "[lsp]\nmode = \"auto\"\nenabled = false\n",
        ] {
            let (errors, _) = apply(text);
            assert_eq!(errors.len(), 1, "{text}: {errors:?}");
            assert!(errors[0].contains("lsp.enabled"), "{}", errors[0]);
            assert!(errors[0].contains("lsp.mode"), "{}", errors[0]);
        }

        // An unknown spelling is refused like every other file value.
        let (errors, _) = apply("[lsp]\nmode = \"sometimes\"\n");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("lsp.mode"), "{}", errors[0]);
        assert!(
            errors[0].contains("\"off\", \"auto\" or \"on\""),
            "{}",
            errors[0]
        );
    }

    /// An idle window exists only for `auto` with a non-zero `idle_secs`: `off`
    /// has no servers, `on` keeps its pre-warmed ones up, and `0` is the
    /// documented "never stop" sentinel.
    #[test]
    fn lsp_idle_stop_only_applies_to_auto_with_a_window() {
        for (mode, idle, wanted) in [
            (LspMode::Off, 300, None),
            (LspMode::On, 300, None),
            (LspMode::Auto, 0, None),
            (LspMode::Auto, 300, Some(300)),
            (LspMode::Auto, 45, Some(45)),
        ] {
            let cfg = AgentConfig {
                lsp: mode,
                lsp_idle_secs: idle,
                ..AgentConfig::default()
            };
            assert_eq!(
                cfg.lsp_idle_stop(),
                wanted.map(std::time::Duration::from_secs),
                "{mode:?} / {idle}"
            );
        }
    }

    /// Every cell of the decision table: the session default × what the agent
    /// is. Main agents, write sub-agents and revived sub-agents all arrive here
    /// as `read_only = false`; read-only profiles and read-only sub-agents as
    /// `read_only = true` — one shared derivation, no per-caller branch.
    #[test]
    fn effective_sandbox_matches_the_decision_table() {
        // Session `none` is a global opt-out: nothing is confined.
        assert_eq!(
            effective_sandbox(SandboxMode::None, false),
            SandboxMode::None
        );
        assert_eq!(
            effective_sandbox(SandboxMode::None, true),
            SandboxMode::None
        );

        // Session `write`: writers get write confinement, readers read.
        assert_eq!(
            effective_sandbox(SandboxMode::Write, false),
            SandboxMode::Write
        );
        assert_eq!(
            effective_sandbox(SandboxMode::Write, true),
            SandboxMode::Read
        );

        // Session `read`: a write-capable agent floors at `write` (its
        // writable roots confine it anyway); a read-only agent gets read.
        assert_eq!(
            effective_sandbox(SandboxMode::Read, false),
            SandboxMode::Write
        );
        assert_eq!(
            effective_sandbox(SandboxMode::Read, true),
            SandboxMode::Read
        );

        // The sub-agent rows are those same two inputs: a sub-agent's config is
        // a clone of the base (so `sandbox` is inherited) with `read_only`
        // already final — including a revived sub-agent, which clones the base
        // the same way and takes a write slot.
        let base = AgentConfig {
            sandbox: SandboxMode::Write,
            ..Default::default()
        };
        let write_sub = AgentConfig {
            read_only: false,
            ..base.clone()
        };
        let read_sub = AgentConfig {
            read_only: true,
            ..base.clone()
        };
        let revived = write_sub.clone(); // task_revive: same clone, same derivation
        assert_eq!(
            effective_sandbox(write_sub.sandbox, write_sub.read_only),
            SandboxMode::Write
        );
        assert_eq!(
            effective_sandbox(read_sub.sandbox, read_sub.read_only),
            SandboxMode::Read
        );
        assert_eq!(
            effective_sandbox(revived.sandbox, revived.read_only),
            SandboxMode::Write
        );
    }

    /// The untrusted jail sets every field it owns and clears any profile
    /// declaration, so nothing announces a mode that is not governing. It
    /// leaves `read_only` alone: the effective mode alone decides the jailed
    /// read-only posture.
    #[test]
    fn applying_the_untrusted_jail_sets_every_field_and_clears_a_declaration() {
        let mut cfg = AgentConfig {
            sandbox: SandboxMode::None,
            read_only: false,
            declared_sandbox: Some(SandboxMode::Jail),
            session_sandbox: SandboxMode::None,
            sandbox_flag: Some(SandboxMode::None),
            project_trusted: true,
            ..Default::default()
        };
        cfg.apply_untrusted_jail();
        assert_eq!(cfg.sandbox, SandboxMode::Jail);
        assert!(!cfg.read_only, "jail does not need read_only to hold");
        assert_eq!(
            effective_sandbox(cfg.sandbox, cfg.read_only),
            SandboxMode::Jail
        );
        assert_eq!(cfg.session_sandbox, SandboxMode::Jail);
        assert_eq!(cfg.declared_sandbox, None);
        assert_eq!(cfg.sandbox_flag, None, "apply_jail clears sandbox_flag");
        assert!(!cfg.project_trusted);

        // Plain `apply_jail` (trust-gate / running-mode jail) clears it too.
        let mut forced = AgentConfig {
            sandbox: SandboxMode::None,
            session_sandbox: SandboxMode::None,
            sandbox_flag: Some(SandboxMode::Write),
            project_trusted: true,
            ..Default::default()
        };
        forced.apply_jail();
        assert_eq!(forced.sandbox_flag, None);
        assert_eq!(forced.sandbox, SandboxMode::Jail);
        assert!(forced.project_trusted, "apply_jail keeps the trust answer");
    }

    /// The command-line sandbox flag wins over every declaration and session
    /// mode; without a flag, session `jail` holds over a declaration, otherwise
    /// the declaration wins, and `session` is the fallback.
    #[test]
    fn sandbox_after_profile_flag_always_wins_and_jail_still_holds_without_one() {
        let modes = [
            SandboxMode::None,
            SandboxMode::Write,
            SandboxMode::Read,
            SandboxMode::Jail,
        ];
        for session in modes {
            for declared in [
                None,
                Some(SandboxMode::None),
                Some(SandboxMode::Write),
                Some(SandboxMode::Read),
                Some(SandboxMode::Jail),
            ] {
                for flag in [None].into_iter().chain(modes.into_iter().map(Some)) {
                    let expected = match flag {
                        Some(f) => f,
                        None => match (session, declared) {
                            (SandboxMode::Jail, Some(_)) => SandboxMode::Jail,
                            (_, Some(d)) => d,
                            (_, None) => session,
                        },
                    };
                    assert_eq!(
                        session_sandbox_after_profile(session, declared, flag),
                        expected,
                        "session={session:?} declared={declared:?} flag={flag:?}"
                    );
                }
            }
        }
    }

    /// `sandbox_flag` is runtime-only: config `sandbox` and `$HRDR_SANDBOX`
    /// never set it, neither `sandbox_flag` nor `builtin_only` is accepted in
    /// `config.toml`, and `HRDR_SANDBOX` still feeds the `sandbox` baseline.
    #[test]
    fn sandbox_flag_is_never_set_by_config_or_env_and_unknown_flag_keys_are_refused() {
        assert_eq!(AgentConfig::default().sandbox_flag, None);
        assert!(toml::from_str::<FileConfig>("sandbox_flag = \"none\"\n").is_err());
        let subagent_err = match toml::from_str::<FileConfig>(
            "[[subagent]]\nname = \"auditor\"\nbuiltin_only = true\n",
        ) {
            Ok(_) => panic!("`builtin_only` must be an unknown key in [[subagent]] config"),
            Err(e) => e.to_string(),
        };
        assert!(
            subagent_err.contains("builtin_only"),
            "the config error names `builtin_only`: {subagent_err}"
        );

        hrdr_test_support::with_test_env(|tmp| {
            let cfg_dir = tmp.path().join("config").join("hrdr");
            std::fs::create_dir_all(&cfg_dir).unwrap();
            let prev_env = std::env::var_os("HRDR_SANDBOX");
            struct RestoreEnv(Option<std::ffi::OsString>);
            impl Drop for RestoreEnv {
                fn drop(&mut self) {
                    // SAFETY: `with_test_env` holds `hrdr_test_support`'s env
                    // lock for this closure's whole lifetime.
                    unsafe {
                        match &self.0 {
                            Some(v) => std::env::set_var("HRDR_SANDBOX", v),
                            None => std::env::remove_var("HRDR_SANDBOX"),
                        }
                    }
                }
            }
            let _restore = RestoreEnv(prev_env);

            for (file_mode, env_mode) in [
                ("write", "none"),
                ("read", "write"),
                ("jail", "read"),
                ("none", "jail"),
            ] {
                std::fs::write(
                    cfg_dir.join("config.toml"),
                    format!("sandbox = \"{file_mode}\"\n"),
                )
                .unwrap();
                // SAFETY: serialized by `with_test_env`'s env lock; restored by
                // `RestoreEnv` before that lock is released.
                unsafe { std::env::set_var("HRDR_SANDBOX", env_mode) };
                let cfg = AgentConfig::load_checked().expect("valid config and env");
                assert_eq!(cfg.sandbox, env_mode.parse().unwrap(), "HRDR_SANDBOX wins");
                assert_eq!(
                    cfg.sandbox_flag, None,
                    "file={file_mode} env={env_mode} never set sandbox_flag"
                );
            }
        });
    }
}

#[cfg(test)]
mod auto_compact_size_tests {
    use super::*;

    #[test]
    fn auto_compact_size_parses_a_share_and_a_token_count() {
        assert_eq!(
            AutoCompactSize::parse("50%"),
            Ok(AutoCompactSize::Percent(50))
        );
        assert_eq!(
            AutoCompactSize::parse(" 100% "),
            Ok(AutoCompactSize::Percent(100))
        );
        assert_eq!(
            AutoCompactSize::parse("100000"),
            Ok(AutoCompactSize::Tokens(100_000))
        );
        assert_eq!(
            AutoCompactSize::parse(&u32::MAX.to_string()),
            Ok(AutoCompactSize::Tokens(u32::MAX))
        );

        // Both spellings round-trip through the renderer the notices use.
        assert_eq!(AutoCompactSize::Percent(50).as_str(), "50%");
        assert_eq!(AutoCompactSize::Tokens(100_000).as_str(), "100000");

        // A share needs the window; an absolute count does not.
        assert_eq!(
            AutoCompactSize::Percent(50).tokens(Some(200_000)),
            Some(100_000)
        );
        assert_eq!(AutoCompactSize::Percent(50).tokens(None), None);
        assert_eq!(AutoCompactSize::Tokens(120_000).tokens(None), Some(120_000));
        assert_eq!(
            AutoCompactSize::Tokens(120_000).tokens(Some(200_000)),
            Some(120_000)
        );

        // Both file spellings route through the same parser.
        let fc: FileConfig = toml::from_str("auto_compact_size = \"50%\"").unwrap();
        assert_eq!(fc.auto_compact_size, Some(AutoCompactSize::Percent(50)));
        let fc: FileConfig = toml::from_str("auto_compact_size = 100000").unwrap();
        assert_eq!(fc.auto_compact_size, Some(AutoCompactSize::Tokens(100_000)));
    }

    #[test]
    fn auto_compact_size_rejects_anything_else() {
        for value in ["", "0", "0%", "101%", "-1", "50.5%", "1.5", "true", "lots"] {
            let err = AutoCompactSize::parse(value).expect_err(value);
            assert!(
                err.contains("auto_compact_size")
                    && err.contains("\"50%\"")
                    && err.contains("100000"),
                "{value:?}: {err}"
            );
        }

        // The file deserializer refuses the other TOML types with the same text
        // rather than a bare serde "did not match any variant".
        for text in [
            "auto_compact_size = true",
            "auto_compact_size = 1.5",
            // Integral floats stringify to an integer; the deserializer must
            // still refuse the TOML type, not accept 16384.0 as a count.
            "auto_compact_size = 16384.0",
            "auto_compact_size = []",
        ] {
            let err = match toml::from_str::<FileConfig>(text) {
                Ok(_) => panic!("{text} must be refused"),
                Err(e) => e.to_string(),
            };
            assert!(
                err.contains("must be a percentage"),
                "{text}: the parser's own message, not a bare serde variant error: {err}"
            );
        }
    }

    #[test]
    fn auto_compact_size_below_the_floor_is_a_config_error() {
        // Default floor: 16_384.
        let fc: FileConfig = toml::from_str("auto_compact_size = 10000").unwrap();
        let errors = fc.validate(true);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("auto_compact_size"), "{}", errors[0]);
        assert!(errors[0].contains("10000"), "{}", errors[0]);
        assert!(errors[0].contains("16384"), "{}", errors[0]);

        // At the floor is legal.
        let fc: FileConfig = toml::from_str("auto_compact_size = 16384").unwrap();
        assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));

        // The floor rises with the verbatim tail the summary must keep.
        let fc: FileConfig =
            toml::from_str("preserve_recent_tokens = 20000\nauto_compact_size = 18000").unwrap();
        let errors = fc.validate(true);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("18000"), "{}", errors[0]);
        assert!(errors[0].contains("20000"), "{}", errors[0]);
        assert!(
            errors[0].contains("minimum"),
            "the error names the floor: {}",
            errors[0]
        );

        let fc: FileConfig =
            toml::from_str("preserve_recent_tokens = 20000\nauto_compact_size = 20000").unwrap();
        assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
    }

    /// One lock for every test that touches `HRDR_MODEL`: `set_var` is
    /// process-global, and two tests racing on it would see each other's value.
    static HRDR_MODEL_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The warning actually reaches the load diagnostics, not just the parser:
    /// `main` prints these and keeps the configured model.
    #[test]
    fn a_bad_hrdr_model_env_spec_reaches_the_load_warnings() {
        const VAR: &str = "HRDR_MODEL";
        let _lock = HRDR_MODEL_ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let previous = std::env::var_os(VAR);
        // SAFETY: the lock makes this the only thread touching VAR, and nothing
        // else in the process reads it while the lock is held.
        unsafe { std::env::set_var(VAR, "opencode/x") };
        let (_, diags) = AgentConfig::load_diagnosed();
        unsafe {
            match previous {
                Some(value) => std::env::set_var(VAR, value),
                None => std::env::remove_var(VAR),
            }
        }
        assert!(
            diags
                .warnings
                .iter()
                .any(|w| w.contains("HRDR_MODEL=opencode/x")),
            "the load reports it: {:?}",
            diags.warnings
        );
    }

    /// A `$HRDR_MODEL` that is not UTF-8 is reported, not read as "unset" — the
    /// difference between starting on the configured model and silently ignoring
    /// the variable the user set.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_hrdr_model_is_reported_not_read_as_unset() {
        use std::os::unix::ffi::OsStringExt;

        const VAR: &str = "HRDR_MODEL";
        let _lock = HRDR_MODEL_ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let previous = std::env::var_os(VAR);
        // SAFETY: the shared lock makes this the only thread touching VAR.
        unsafe { std::env::set_var(VAR, std::ffi::OsString::from_vec(vec![0xff, b'x'])) };
        let (_, diags) = AgentConfig::load_diagnosed();
        let ignored = super::env_model_spec();
        unsafe {
            match previous {
                Some(value) => std::env::set_var(VAR, value),
                None => std::env::remove_var(VAR),
            }
        }
        assert!(ignored.is_none(), "there is no spec to read");
        assert!(
            diags.warnings.iter().any(|w| w.contains("not valid UTF-8")),
            "the load says why it was ignored: {:?}",
            diags.warnings
        );
    }

    /// A `$HRDR_MODEL` hrdr cannot read is a warning that keeps the configured
    /// model — never a silent start on a different identity.
    #[test]
    fn a_bad_hrdr_model_env_spec_is_reported_not_swallowed() {
        use super::parse_env_model;
        assert_eq!(parse_env_model(None).unwrap(), None);
        assert_eq!(parse_env_model(Some("   ")).unwrap(), None);
        assert!(parse_env_model(Some("zen://x")).is_ok());
        assert!(parse_env_model(Some("kimi-k2")).is_ok());
        let err = parse_env_model(Some("opencode/x")).unwrap_err();
        assert!(err.contains("HRDR_MODEL=opencode/x"), "{err}");
        assert!(
            err.contains("opencode://x"),
            "it says how to write it: {err}"
        );
        assert!(err.contains("keeping the configured model"), "{err}");
    }

    #[test]
    fn env_setter_auto_compact_size_sets_and_reports_bad_values() {
        let setter = ENV_SETTERS
            .iter()
            .find(|(name, _)| *name == "HRDR_AUTO_COMPACT_SIZE")
            .map(|(_, set)| *set)
            .expect("HRDR_AUTO_COMPACT_SIZE is wired into ENV_SETTERS");
        let mut cfg = AgentConfig::default();

        setter(&mut cfg, "50%").unwrap();
        assert_eq!(cfg.auto_compact_size, Some(AutoCompactSize::Percent(50)));

        setter(&mut cfg, "100000").unwrap();
        assert_eq!(
            cfg.auto_compact_size,
            Some(AutoCompactSize::Tokens(100_000))
        );

        // Bad spellings warn (an Err the caller turns into a warning) and keep
        // the value already set.
        let err = setter(&mut cfg, "lots").expect_err("bad text warns");
        assert!(err.contains("auto_compact_size"), "{err}");
        assert!(err.contains("\"50%\""), "{err}");
        assert_eq!(
            cfg.auto_compact_size,
            Some(AutoCompactSize::Tokens(100_000))
        );

        // Below the floor is refused the same way, naming the floor.
        let err = setter(&mut cfg, "10000").expect_err("below the floor warns");
        assert!(err.contains("10000") && err.contains("16384"), "{err}");
        assert_eq!(
            cfg.auto_compact_size,
            Some(AutoCompactSize::Tokens(100_000))
        );

        // And the floor follows preserve_recent_tokens.
        cfg.preserve_recent_tokens = 20_000;
        let err = setter(&mut cfg, "18000").expect_err("below the tail warns");
        assert!(err.contains("18000") && err.contains("20000"), "{err}");
        assert_eq!(
            cfg.auto_compact_size,
            Some(AutoCompactSize::Tokens(100_000))
        );
    }

    /// The setting is unset by default: the 70% share is the policy's default,
    /// resolved against the model's window, so a configured `"70%"` stays a
    /// configured value (and is honoured as written, whatever the window).
    #[test]
    fn auto_compact_size_is_unset_by_default() {
        let default = AgentConfig::default();
        assert_eq!(
            default.auto_compact_size, None,
            "nothing is configured, so the policy decides the default share"
        );
        assert_eq!(
            crate::DEFAULT_AUTO_COMPACT_PERCENT,
            70,
            "which is 70% of the model's window"
        );
        let mut cfg = AgentConfig::default();
        cfg.apply_file(toml::from_str("auto_compact_size = \"70%\"").unwrap());
        assert_eq!(
            cfg.auto_compact_size,
            Some(AutoCompactSize::Percent(70)),
            "a spelled-out 70% is a configured size, not the default"
        );
    }

    #[test]
    fn auto_compact_size_layers_onto_the_config() {
        // Default: unset; an empty config leaves it unset.
        let mut cfg = AgentConfig::default();
        assert_eq!(cfg.auto_compact_size, None);
        cfg.apply_file(toml::from_str("").unwrap());
        assert_eq!(cfg.auto_compact_size, None);

        // Config file: either spelling.
        cfg.apply_file(toml::from_str("auto_compact_size = \"50%\"").unwrap());
        assert_eq!(cfg.auto_compact_size, Some(AutoCompactSize::Percent(50)));

        cfg.apply_file(toml::from_str("auto_compact_size = 120000").unwrap());
        assert_eq!(
            cfg.auto_compact_size,
            Some(AutoCompactSize::Tokens(120_000))
        );

        // Environment over the file.
        let setter = ENV_SETTERS
            .iter()
            .find(|(name, _)| *name == "HRDR_AUTO_COMPACT_SIZE")
            .map(|(_, set)| *set)
            .unwrap();
        setter(&mut cfg, "90000").unwrap();
        assert_eq!(cfg.auto_compact_size, Some(AutoCompactSize::Tokens(90_000)));
    }
}

#[cfg(test)]
mod launch_overrides_tests {
    use super::*;

    /// A config reload re-reads the file; the launch flags are layered back on
    /// top, so a value the user typed on the command line survives the edit.
    #[test]
    fn launch_flags_outrank_reloaded_file_values() {
        let mut reloaded = AgentConfig {
            effort: Some("low".to_string()),
            auto_compact: false,
            auto_compact_size: Some(AutoCompactSize::Percent(50)),
            compaction_reserved: 8_000,
            ..Default::default()
        };
        let overrides = LaunchOverrides {
            effort: Some("high".to_string()),
            auto_compact: Some(true),
            auto_compact_size: Some(AutoCompactSize::Tokens(42_000)),
            compaction_reserved: Some(16_384),
        };
        overrides.apply(&mut reloaded);
        assert_eq!(reloaded.effort.as_deref(), Some("high"));
        assert!(reloaded.auto_compact);
        assert_eq!(
            reloaded.auto_compact_size,
            Some(AutoCompactSize::Tokens(42_000))
        );
        assert_eq!(reloaded.compaction_reserved, 16_384);

        // A flag the user did not pass leaves the reloaded value alone.
        LaunchOverrides::default().apply(&mut reloaded);
        assert_eq!(reloaded.effort.as_deref(), Some("high"));
        assert!(reloaded.auto_compact);
    }
}

#[cfg(test)]
mod retention_config_tests {
    use super::*;

    #[test]
    fn toml_parses_every_retention_key() {
        let fc: FileConfig = toml::from_str(
            r#"
            retention_session_compress_after = 100
            retention_session_purge_after = 200
            retention_subagent_compress_after = 300
            retention_subagent_purge_after = 400
            retention_command_purge_after = 450
            retention_sweep_start_after = 500
            retention_sweep_idle_after = 600
            retention_sweep_interval = 700
            retention_purge_named_sessions = true
            retention_keep_recent = 25
            "#,
        )
        .unwrap();
        assert!(fc.validate(true).is_empty());
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        assert_eq!(cfg.retention_session_compress_after, Some(100));
        assert_eq!(cfg.retention_session_purge_after, Some(200));
        assert_eq!(cfg.retention_subagent_compress_after, Some(300));
        assert_eq!(cfg.retention_subagent_purge_after, Some(400));
        assert_eq!(cfg.retention_command_purge_after, Some(450));
        assert_eq!(cfg.retention_sweep_start_after, Some(500));
        assert_eq!(cfg.retention_sweep_idle_after, Some(600));
        assert_eq!(cfg.retention_sweep_interval, Some(700));
        assert!(cfg.retention_purge_named_sessions);
        assert_eq!(cfg.retention_keep_recent, 25);
    }

    /// Deprecated in 0.22.0 and removed in 0.23.0, so
    /// `deny_unknown_fields` now refuses them as unknown keys — a config still
    /// carrying one is a parse error, not a silent no-op.
    #[test]
    fn deprecated_session_toml_keys_are_unknown_fields() {
        for key in ["session_compress_after", "session_purge_after"] {
            let Err(err) = toml::from_str::<FileConfig>(&format!("{key} = 111")) else {
                panic!("{key} must be rejected");
            };
            assert!(err.to_string().contains("unknown field"), "{key}: {err}");
            assert!(
                err.to_string().contains(key),
                "the error names the offending key: {err}"
            );
        }
    }

    #[test]
    fn env_setters_cover_every_retention_var() {
        let find = |name: &str| {
            ENV_SETTERS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, set)| *set)
                .unwrap_or_else(|| panic!("{name} missing from ENV_SETTERS"))
        };

        let mut cfg = AgentConfig::default();
        find("HRDR_RETENTION_SESSION_COMPRESS_AFTER")(&mut cfg, "101").unwrap();
        find("HRDR_RETENTION_SESSION_PURGE_AFTER")(&mut cfg, "202").unwrap();
        find("HRDR_RETENTION_SUBAGENT_COMPRESS_AFTER")(&mut cfg, "303").unwrap();
        find("HRDR_RETENTION_SUBAGENT_PURGE_AFTER")(&mut cfg, "404").unwrap();
        find("HRDR_RETENTION_COMMAND_PURGE_AFTER")(&mut cfg, "405").unwrap();
        find("HRDR_RETENTION_SWEEP_START_AFTER")(&mut cfg, "505").unwrap();
        find("HRDR_RETENTION_SWEEP_IDLE_AFTER")(&mut cfg, "606").unwrap();
        find("HRDR_RETENTION_SWEEP_INTERVAL")(&mut cfg, "707").unwrap();
        find("HRDR_RETENTION_PURGE_NAMED_SESSIONS")(&mut cfg, "true").unwrap();
        find("HRDR_RETENTION_KEEP_RECENT")(&mut cfg, "0").unwrap();

        assert_eq!(cfg.retention_session_compress_after, Some(101));
        assert_eq!(cfg.retention_session_purge_after, Some(202));
        assert_eq!(cfg.retention_subagent_compress_after, Some(303));
        assert_eq!(cfg.retention_subagent_purge_after, Some(404));
        assert_eq!(cfg.retention_command_purge_after, Some(405));
        assert_eq!(cfg.retention_sweep_start_after, Some(505));
        assert_eq!(cfg.retention_sweep_idle_after, Some(606));
        assert_eq!(cfg.retention_sweep_interval, Some(707));
        assert!(cfg.retention_purge_named_sessions);
        assert_eq!(cfg.retention_keep_recent, 0);

        // Invalid boolean warns and preserves current value.
        assert!(find("HRDR_RETENTION_PURGE_NAMED_SESSIONS")(&mut cfg, "maybe").is_err());
        assert!(cfg.retention_purge_named_sessions);

        // The removed spellings must not sneak back in: the retention variables
        // are read only through `ENV_SETTERS`, so the removed rows are the only
        // way these two names could be picked up.
        for name in ["HRDR_SESSION_COMPRESS_AFTER", "HRDR_SESSION_PURGE_AFTER"] {
            assert!(
                ENV_SETTERS.iter().all(|(n, _)| *n != name),
                "{name} must not be in ENV_SETTERS"
            );
        }
    }

    #[test]
    fn retention_policy_maps_every_field() {
        let default_cfg = AgentConfig::default();
        assert_eq!(
            default_cfg.retention_policy(),
            crate::RetentionPolicy::default()
        );

        let cfg = AgentConfig {
            retention_session_compress_after: Some(10),
            retention_session_purge_after: Some(20),
            retention_subagent_compress_after: Some(30),
            retention_subagent_purge_after: Some(40),
            retention_command_purge_after: Some(50),
            retention_purge_named_sessions: true,
            retention_keep_recent: 7,
            ..Default::default()
        };
        assert_eq!(
            cfg.retention_policy(),
            crate::RetentionPolicy {
                session_compress_after: Some(10),
                session_purge_after: Some(20),
                subagent_compress_after: Some(30),
                subagent_purge_after: Some(40),
                command_purge_after: Some(50),
                purge_named_sessions: true,
                keep_recent: 7,
            }
        );
    }

    /// The live sub-agent window is the purge setting, and the `0`/`None` that
    /// disables the purge means the run is never released.
    #[test]
    fn the_live_subagent_window_is_the_purge_setting_or_never() {
        use std::time::Duration;

        assert_eq!(
            AgentConfig::default().subagent_retention_window(),
            Duration::from_secs(DEFAULT_RETENTION_SUBAGENT_PURGE_AFTER)
        );
        assert_eq!(
            AgentConfig {
                retention_subagent_purge_after: Some(90),
                ..Default::default()
            }
            .subagent_retention_window(),
            Duration::from_secs(90)
        );
        for never in [Some(0), None] {
            assert_eq!(
                AgentConfig {
                    retention_subagent_purge_after: never,
                    ..Default::default()
                }
                .subagent_retention_window(),
                Duration::MAX,
                "a disabled purge ({never:?}) never releases the run"
            );
        }
    }

    /// The finished-command window is the purge setting too, and the `0`/`None`
    /// that disables the purge means the row is never dropped.
    #[test]
    fn the_command_window_is_the_purge_setting_or_never() {
        use std::time::Duration;

        assert_eq!(
            AgentConfig::default().command_retention_window(),
            Duration::from_secs(DEFAULT_RETENTION_COMMAND_PURGE_AFTER)
        );
        assert_eq!(
            AgentConfig {
                retention_command_purge_after: Some(90),
                ..Default::default()
            }
            .command_retention_window(),
            Duration::from_secs(90)
        );
        for never in [Some(0), None] {
            assert_eq!(
                AgentConfig {
                    retention_command_purge_after: never,
                    ..Default::default()
                }
                .command_retention_window(),
                Duration::MAX,
                "a disabled purge ({never:?}) never drops the row"
            );
        }
    }
}

#[cfg(test)]
mod parser_property_tests {
    use super::*;

    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }
    }

    fn mutate_toml(seed: &str, rng: &mut Rng) -> String {
        const SNIPPETS: &[&str] = &[
            "model = \"openrouter://deepseek/deepseek-chat\"\n",
            "model = \"://\"\n",
            "auto_compact = true\n",
            "auto_compact = 0.85\n",
            "auto_compact = -1\n",
            "auto_compact_size = \"50%\"\n",
            "auto_compact_size = 100000\n",
            "auto_compact_size = 0\n",
            "auto_compact_size = 1.5\n",
            "context_window = 0\n",
            "context_window = 999999999999999999\n",
            "max_tokens = 0\n",
            "request_timeout = 0\n",
            "temperature = nan\n",
            "temperature = inf\n",
            "sandbox = \"write\"\n",
            "sandbox = \"invalid\"\n",
            "sandbox_writable_roots = [\"relative/path\", \"/abs/path\"]\n",
            "unknown_key = 123\n",
            "[providers.anthropic]\nbase_url = \"https://a.example\"\n",
            "[providers.claude]\nbase_url = \"https://b.example\"\n",
            "[[hooks]]\nrun = \"echo hi\"\ntimeout_ms = 5000\n",
            "[lsp]\nenabled = true\nwait_ms = 2000\n",
            "[tool_output]\nmax_lines = 0\nmax_bytes = 0\n",
            "[[mcp]]\nname = \"s\"\ncommand = \"echo\"\n",
            "[[subagent]]\nname = \"rev\"\nmodel = \"zen://kimi-k2\"\n",
            "theme = \"dark\"\n",
            "=",
            "[",
            "]",
            "\"",
            "\0",
            "🦀",
            "\r\n",
        ];

        let mut lines: Vec<String> = seed.lines().map(String::from).collect();
        let ops = 1 + rng.gen_range(5);
        for _ in 0..ops {
            match rng.gen_range(4) {
                0 => {
                    let pos = rng.gen_range(lines.len() + 1);
                    lines.insert(pos, SNIPPETS[rng.gen_range(SNIPPETS.len())].to_string());
                }
                1 if !lines.is_empty() => {
                    let idx = rng.gen_range(lines.len());
                    lines.remove(idx);
                }
                2 if !lines.is_empty() => {
                    let idx = rng.gen_range(lines.len());
                    let mut chars: Vec<char> = lines[idx].chars().collect();
                    if !chars.is_empty() {
                        let cut = rng.gen_range(chars.len());
                        chars.truncate(cut);
                        lines[idx] = chars.into_iter().collect();
                    }
                }
                _ => {
                    let idx = rng.gen_range(lines.len() + 1);
                    let chunk = SNIPPETS[rng.gen_range(SNIPPETS.len())];
                    if idx < lines.len() {
                        lines[idx].push_str(chunk);
                    } else {
                        lines.push(chunk.to_string());
                    }
                }
            }
        }
        lines.join("\n")
    }

    #[test]
    fn prop_config_toml_and_env_parsers_fuzz() {
        const VALID_SEEDS: &[&str] = &[
            "",
            r#"
model = "openrouter://deepseek/deepseek-chat"
temperature = 0.2
context_window = 128000
max_tokens = 4096
auto_compact = true
auto_compact_size = "75%"
compaction_reserved = 16384
sandbox = "write"
vim = true
theme = "default"
[tool_output]
max_lines = 500
max_bytes = 32768
[lsp]
enabled = true
wait_secs = 2
"#,
            r#"
model = "zen://kimi-k2"
auto_compact = 0.85
auto_compact_size = 64000
request_timeout = 0
[providers.custom]
base_url = "https://api.example.com/v1"
key_env = "CUSTOM_KEY"
remote = true
[[guardrails]]
pattern = "rm -rf"
message = "blocked"
[[hooks]]
run = "rustfmt {path}"
timeout_secs = 15
[[mcp]]
name = "docs"
url = "https://mcp.example.com"
transport = "http"
"#,
        ];

        // Valid seed configs parse with zero validation or semantic errors.
        for (i, seed) in VALID_SEEDS.iter().enumerate() {
            let fc: FileConfig = toml::from_str(seed)
                .unwrap_or_else(|e| panic!("valid seed {i} failed to parse: {e}"));
            assert!(
                fc.validate(true).is_empty(),
                "valid seed {i} failed validation"
            );
            let mut cfg = AgentConfig::default();
            cfg.apply_file(fc);
            assert!(
                cfg.validate_semantics().is_empty(),
                "valid seed {i} failed semantics"
            );
        }

        let mut rng = Rng(0xC04F_1600_0000_000B);

        // Mutated TOML documents: FileConfig parse, validate, apply_file,
        // validate_semantics, and alias-collision detection must never panic.
        for _ in 0..320 {
            let seed = VALID_SEEDS[rng.gen_range(VALID_SEEDS.len())];
            let doc = mutate_toml(seed, &mut rng);
            let _ = provider_alias_collision_error(&doc, std::path::Path::new("config.toml"));
            if let Ok(fc) = toml::from_str::<FileConfig>(&doc) {
                let _ = fc.validate(true);
                let _ = fc.validate(false);
                let mut cfg = AgentConfig::default();
                cfg.apply_file(fc);
                let _ = cfg.validate_semantics();
            }
        }

        // Pure env/scalar parsers & all ENV_SETTERS under adversarial strings.
        const VALUE_TOKENS: &[&str] = &[
            "",
            " ",
            "0",
            "1",
            "-1",
            "50%",
            "0%",
            "100%",
            "101%",
            "255%",
            "256%",
            "100000",
            "4294967295",
            "4294967296",
            "18446744073709551615",
            "true",
            "FALSE",
            "yes",
            "no",
            "on",
            "off",
            "0.0",
            "0.85",
            "NaN",
            "inf",
            "-inf",
            "write",
            "read",
            "jail",
            "none",
            "zen://kimi-k2",
            "://",
            "opencode/x",
            "%",
            "🦀",
            "\0",
        ];

        for _ in 0..320 {
            let n = rng.gen_range(4);
            let mut raw = String::new();
            for _ in 0..n {
                raw.push_str(VALUE_TOKENS[rng.gen_range(VALUE_TOKENS.len())]);
            }

            if let Ok(sz) = AutoCompactSize::parse(&raw) {
                // Round-trip & bounds invariant on AutoCompactSize.
                assert_eq!(AutoCompactSize::parse(&sz.as_str()), Ok(sz));
                match sz {
                    AutoCompactSize::Percent(p) => assert!((1..=100).contains(&p)),
                    AutoCompactSize::Tokens(t) => assert!(t >= 1),
                }
                let _ = sz.tokens(Some(128_000));
                let _ = sz.tokens(Some(u32::MAX));
                let _ = sz.tokens(None);
            }
            let _ = parse_env_bool(&raw);
            let _ = parse_toggle_or_num(&raw);
            let _ = parse_env_model(Some(&raw));

            let mut cfg = AgentConfig::default();
            for (_, setter) in ENV_SETTERS {
                let _ = setter(&mut cfg, &raw);
            }
        }
    }

    #[test]
    fn peer_listen_addr_parses_from_toml_env_and_rejects_invalid_addresses() {
        // Off by default.
        assert_eq!(AgentConfig::default().peer_listen_addr, None);

        // Valid IPv4 and IPv6 addresses parse cleanly and validate with no errors.
        for valid in ["127.0.0.1:9876", "0.0.0.0:9876", "[::1]:9876"] {
            let fc: FileConfig = toml::from_str(&format!("peer_listen_addr = {valid:?}")).unwrap();
            assert!(
                fc.validate(true).is_empty(),
                "expected {valid:?} to be valid"
            );
            let mut cfg = AgentConfig::default();
            cfg.apply_file(fc);
            assert_eq!(cfg.peer_listen_addr.as_deref(), Some(valid));
        }

        // Empty or malformed addresses are rejected by FileConfig::validate.
        for invalid in [
            "",
            "   ",
            "localhost:9876",
            "127.0.0.1",
            "999.999.999.999:80",
        ] {
            let fc: FileConfig =
                toml::from_str(&format!("peer_listen_addr = {invalid:?}")).unwrap();
            let errors = fc.validate(true);
            assert!(
                errors.iter().any(|e| e.contains("peer_listen_addr")),
                "expected validation error for {invalid:?}, got {errors:?}"
            );
        }

        // HRDR_PEER_LISTEN_ADDR env setter accepts valid addresses, clears on empty,
        // and rejects invalid addresses without clobbering the previous value.
        let (_, setter) = ENV_SETTERS
            .iter()
            .find(|(name, _)| *name == "HRDR_PEER_LISTEN_ADDR")
            .expect("HRDR_PEER_LISTEN_ADDR registered in ENV_SETTERS");
        let mut cfg = AgentConfig::default();
        setter(&mut cfg, "127.0.0.1:4567").unwrap();
        assert_eq!(cfg.peer_listen_addr.as_deref(), Some("127.0.0.1:4567"));

        assert!(setter(&mut cfg, "not-a-socket-addr").is_err());
        assert_eq!(cfg.peer_listen_addr.as_deref(), Some("127.0.0.1:4567"));

        setter(&mut cfg, "   ").unwrap();
        assert_eq!(cfg.peer_listen_addr, None);
    }

    #[test]
    fn acp_provider_toml_parses_and_validates_cleanly() {
        let doc = r#"
[providers.my_acp]
kind = "acp"
command = "custom-acp-bin"
args = ["--stdio", "--mode=fast"]
env = { CUSTOM_FLAG = "1", TOKEN = "abc" }
"#;
        let fc: FileConfig = toml::from_str(doc).expect("valid ACP provider TOML parses");
        let errors = fc.validate(true);
        assert!(errors.is_empty(), "expected no errors, got {errors:?}");

        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);

        let resolved = cfg
            .resolve_provider("my_acp")
            .expect("configured ACP provider resolves");
        assert_eq!(resolved.kind, ResolvedProviderKind::Custom);
        assert!(!resolved.remote, "ACP providers never require an API key");
        assert!(resolved.base_url.is_empty());
        assert_eq!(
            provider_auth_state("my_acp", &resolved, Some("parent-key"), Some("")),
            ProviderAuthState::Keyless
        );
        assert_eq!(
            resolve_api_key("my_acp", &resolved, Some("parent-key"), Some("")),
            None
        );

        let spec = resolved.acp.expect("ACP spec populated");
        assert_eq!(spec.name, "my_acp");
        assert_eq!(spec.command, "custom-acp-bin");
        assert_eq!(spec.args, vec!["--stdio", "--mode=fast"]);
        assert_eq!(spec.env.get("CUSTOM_FLAG").map(String::as_str), Some("1"));
        assert_eq!(spec.env.get("TOKEN").map(String::as_str), Some("abc"));

        assert_eq!(cfg.resolve_acp_provider("my_acp"), Some(spec));
    }

    /// `max_cost` from config.toml is checked like the CLI flag: a negative or
    /// non-finite value is a hard config error, and a finite non-negative one
    /// passes.
    #[test]
    fn max_cost_in_the_config_file_must_be_finite_and_non_negative() {
        for text in [
            "max_cost = -1.0",
            "max_cost = nan",
            "max_cost = inf",
            "max_cost = -inf",
        ] {
            let fc: FileConfig = toml::from_str(text).unwrap_or_else(|e| panic!("{text}: {e}"));
            let errors = fc.validate(true);
            assert!(
                errors.iter().any(|e| e.contains("max_cost")),
                "{text} must be refused: {errors:?}"
            );
        }
        for text in ["max_cost = 0.0", "max_cost = 5.0"] {
            let fc: FileConfig = toml::from_str(text).unwrap();
            assert!(fc.validate(true).is_empty(), "{text}");
        }
    }

    #[test]
    fn acp_provider_validation_rejects_missing_command_and_http_fields() {
        // 1. kind = "acp" missing command.
        let fc: FileConfig = toml::from_str(
            r#"
[providers.broken_acp]
kind = "acp"
"#,
        )
        .unwrap();
        let errs = fc.validate(true);
        assert!(
            errs.iter().any(|e| e.contains("broken_acp.command")),
            "expected missing command error, got {errs:?}"
        );

        // 2. kind = "acp" rejects base_url, key_env, api_key, api_version, headers.
        let fc: FileConfig = toml::from_str(
            r#"
[providers.bad_http_fields]
kind = "acp"
command = "agy"
base_url = "https://example.invalid/v1"
key_env = "SOME_KEY"
api_key = "secret"
api_version = "2025-01-01"
headers = { "X-Custom" = "value" }
"#,
        )
        .unwrap();
        let errs = fc.validate(true);
        for field in ["base_url", "key_env", "api_key", "api_version", "headers"] {
            assert!(
                errs.iter()
                    .any(|e| e.contains(&format!("bad_http_fields.{field}"))),
                "expected validation error for {field}, got {errs:?}"
            );
        }

        // 3. kind = "openai" (default) rejects empty base_url and ACP fields.
        let fc: FileConfig = toml::from_str(
            r#"
[providers.bad_openai]
command = "agy"
args = ["acp"]
env = { FOO = "bar" }
"#,
        )
        .unwrap();
        let errs = fc.validate(true);
        for field in ["base_url", "command", "args", "env"] {
            assert!(
                errs.iter()
                    .any(|e| e.contains(&format!("bad_openai.{field}"))),
                "expected validation error for {field}, got {errs:?}"
            );
        }

        // 4. deny_unknown_fields still rejects typos in [providers.<name>].
        assert!(
            toml::from_str::<FileConfig>(
                r#"
[providers.typo_acp]
kind = "acp"
command = "agy"
bogus_key = true
"#
            )
            .is_err(),
            "unknown fields on ProviderConfig must still be rejected"
        );
    }

    #[test]
    fn resolve_provider_resolves_builtin_acp_presets_and_user_shadows_them() {
        let cfg = AgentConfig::default();
        for (name, expected_cmd, expected_args) in [
            ("agy", "agy", vec!["acp"]),
            ("opencode-acp", "opencode", vec!["acp"]),
            ("gemini-acp", "gemini", vec!["--acp"]),
            ("claude-acp", "claude-agent-acp", vec!["--hide-claude-auth"]),
            ("codex-acp", "codex-acp", vec![]),
            ("grok-acp", "grok", vec!["agent", "stdio"]),
        ] {
            let p = cfg
                .resolve_provider(name)
                .unwrap_or_else(|| panic!("built-in ACP preset '{name}' must resolve"));
            assert_eq!(p.kind, ResolvedProviderKind::BuiltIn, "{name}");
            assert!(!p.remote, "{name} must have remote = false");
            assert_eq!(
                provider_auth_state(name, &p, None, None),
                ProviderAuthState::Keyless,
                "{name} must not report Missing auth"
            );
            let spec = p.acp.expect("built-in ACP preset populates acp spec");
            assert_eq!(spec.name, name);
            assert_eq!(spec.command, expected_cmd);
            assert_eq!(spec.args, expected_args);
        }

        // User [providers.agy] shadows the built-in preset cleanly.
        let mut shadowed = AgentConfig::default();
        shadowed.providers.insert(
            "agy".to_string(),
            ProviderConfig {
                kind: Some(ProviderProtocol::Acp),
                command: Some("/custom/bin/agy".to_string()),
                args: vec!["acp".to_string(), "--profile=work".to_string()],
                ..Default::default()
            },
        );
        let p = shadowed
            .resolve_provider("agy")
            .expect("shadowed agy resolves");
        assert_eq!(p.kind, ResolvedProviderKind::Custom);
        let spec = p.acp.expect("shadowed agy has custom ACP spec");
        assert_eq!(spec.command, "/custom/bin/agy");
        assert_eq!(spec.args, vec!["acp", "--profile=work"]);

        // acp_server_specs_in_path combines configured providers with detected
        // installed presets on PATH while letting user config shadow built-ins.
        let bin_dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let make_exec = |dir: &std::path::Path, name: &str| {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join(name);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        #[cfg(windows)]
        let make_exec = |dir: &std::path::Path, name: &str| {
            std::fs::write(dir.join(format!("{name}.exe")), b"").unwrap();
        };
        make_exec(bin_dir.path(), "agy");
        make_exec(bin_dir.path(), "gemini");

        let specs = shadowed.acp_server_specs_in_path(Some(bin_dir.path().as_os_str()));
        assert_eq!(
            specs.len(),
            2,
            "shadowed agy + detected gemini-acp: {specs:?}"
        );
        let agy = specs.iter().find(|s| s.name == "agy").unwrap();
        assert_eq!(agy.command, "/custom/bin/agy");
        let gemini = specs.iter().find(|s| s.name == "gemini-acp").unwrap();
        assert_eq!(gemini.command, "gemini");
    }

    #[test]
    fn each_acp_preset_has_its_default_billing() {
        use crate::acp::{
            AcpBilling,
            PROVISIONAL_ACP_BILLING,
        };
        let cfg = AgentConfig::default();
        for (name, billing) in [
            ("claude-acp", AcpBilling::Metered),
            ("agy", AcpBilling::Subscription),
            ("grok-acp", AcpBilling::Subscription),
            ("command-code-acp", AcpBilling::Metered),
            ("opencode-acp", AcpBilling::Metered),
            ("gemini-acp", PROVISIONAL_ACP_BILLING),
            ("codex-acp", PROVISIONAL_ACP_BILLING),
        ] {
            let spec = cfg.resolve_acp_provider(name).expect(name);
            assert_eq!(spec.billing, billing, "{name}");
        }
        assert_eq!(PROVISIONAL_ACP_BILLING, AcpBilling::Metered);

        // A custom ACP provider without `billing` gets the provisional
        // default; one that sets it keeps it.
        let doc = r#"
[providers.mine]
kind = "acp"
command = "my-acp"

[providers.theirs]
kind = "acp"
command = "their-acp"
billing = "subscription"
"#;
        let fc: FileConfig = toml::from_str(doc).unwrap();
        assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        assert_eq!(
            cfg.resolve_acp_provider("mine").unwrap().billing,
            PROVISIONAL_ACP_BILLING
        );
        assert_eq!(
            cfg.resolve_acp_provider("theirs").unwrap().billing,
            AcpBilling::Subscription
        );
    }

    #[test]
    fn billing_is_refused_on_an_openai_provider_and_must_be_a_known_kind() {
        let fc: FileConfig = toml::from_str(
            r#"
[providers.http]
base_url = "https://example.invalid/v1"
billing = "metered"
"#,
        )
        .unwrap();
        let errs = fc.validate(true);
        assert!(
            errs.iter().any(|e| e.contains("providers.http.billing")),
            "{errs:?}"
        );
        assert!(
            toml::from_str::<FileConfig>("[providers.claude-acp]\nbilling = \"prepaid\"\n")
                .is_err(),
            "an unknown billing kind is refused"
        );
    }

    #[test]
    fn auth_methods_is_acp_only_and_reaches_the_resolved_spec() {
        // A custom ACP provider carries its allowlist; one without it carries
        // none.
        let doc = r#"
[providers.mine]
kind = "acp"
command = "my-acp"
auth_methods = ["xai.api_key", "cached_token"]

[providers.plain]
kind = "acp"
command = "plain-acp"
"#;
        let fc: FileConfig = toml::from_str(doc).unwrap();
        assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        assert_eq!(
            cfg.resolve_acp_provider("mine").unwrap().auth_methods,
            vec!["xai.api_key".to_string(), "cached_token".to_string()]
        );
        assert!(
            cfg.resolve_acp_provider("plain")
                .unwrap()
                .auth_methods
                .is_empty()
        );

        // The grok-acp preset has its own, and an override replaces it.
        let cfg = AgentConfig::default();
        assert_eq!(
            cfg.resolve_acp_provider("grok-acp").unwrap().auth_methods,
            vec!["xai.api_key".to_string(), "cached_token".to_string()]
        );
        let fc: FileConfig =
            toml::from_str("[providers.grok-acp]\nauth_methods = [\"cached_token\"]\n").unwrap();
        assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        let spec = cfg.resolve_acp_provider("grok-acp").expect("preset");
        assert_eq!(spec.command, "grok", "still the built-in preset");
        assert_eq!(
            spec.auth_methods,
            vec!["cached_token".to_string()],
            "the override replaces the preset's allowlist"
        );

        // An HTTP provider may not set it.
        let fc: FileConfig = toml::from_str(
            "[providers.http]\nbase_url = \"https://example.invalid/v1\"\nauth_methods = [\"x\"]\n",
        )
        .unwrap();
        let errs = fc.validate(true);
        assert!(
            errs.iter()
                .any(|e| e.contains("providers.http.auth_methods")),
            "{errs:?}"
        );
    }

    #[test]
    fn a_billing_only_entry_overrides_a_preset_and_nothing_else() {
        for doc in [
            "[providers.claude-acp]\nbilling = \"metered\"\n",
            "[providers.claude-acp]\nkind = \"acp\"\nbilling = \"metered\"\n",
        ] {
            let fc: FileConfig = toml::from_str(doc).unwrap();
            let errs = fc.validate(true);
            assert!(errs.is_empty(), "{doc}: {errs:?}");
        }

        // The same entry under a name that is no preset is no override.
        let fc: FileConfig =
            toml::from_str("[providers.not-a-preset]\nbilling = \"metered\"\n").unwrap();
        let errs = fc.validate(true);
        assert!(
            errs.iter().any(|e| e.contains("not-a-preset.base_url")),
            "{errs:?}"
        );
        let fc: FileConfig =
            toml::from_str("[providers.not-a-preset]\nkind = \"acp\"\nbilling = \"metered\"\n")
                .unwrap();
        let errs = fc.validate(true);
        assert!(
            errs.iter().any(|e| e.contains("not-a-preset.command")),
            "{errs:?}"
        );

        // An override takes only `billing` and `auth_methods`.
        let fc: FileConfig = toml::from_str(
            "[providers.claude-acp]\nbilling = \"metered\"\nauth_methods = [\"api-key\"]\n",
        )
        .unwrap();
        assert!(
            fc.validate(true).is_empty(),
            "an override may set auth_methods: {:?}",
            fc.validate(true)
        );
        let fc: FileConfig = toml::from_str(
            "[providers.claude-acp]\nbilling = \"metered\"\nmodel = \"opus\"\nargs = [\"-v\"]\n",
        )
        .unwrap();
        let errs = fc.validate(true);
        for field in ["model", "args"] {
            assert!(
                errs.iter().any(|e| {
                    e.contains(&format!("providers.claude-acp.{field} cannot be set"))
                        && e.contains("kind = \"openai\"")
                }),
                "{field}: {errs:?}"
            );
        }

        // `kind = "openai"` under a preset name is an HTTP provider, still
        // refused without a `base_url`.
        let fc: FileConfig = toml::from_str("[providers.claude-acp]\nkind = \"openai\"\n").unwrap();
        let errs = fc.validate(true);
        assert!(
            errs.iter()
                .any(|e| e.contains("claude-acp.base_url must be non-empty")),
            "{errs:?}"
        );
    }

    #[test]
    fn a_billing_only_entry_keeps_the_presets_command_and_flips_its_billing() {
        use crate::acp::AcpBilling;
        let fc: FileConfig =
            toml::from_str("[providers.claude-acp]\nbilling = \"subscription\"\n").unwrap();
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);

        let resolved = cfg.resolve_provider("claude-acp").expect("resolves");
        assert_eq!(
            resolved.kind,
            ResolvedProviderKind::BuiltIn,
            "still the built-in preset"
        );
        let spec = resolved.acp.expect("ACP spec");
        assert_eq!(spec.command, "claude-agent-acp");
        assert_eq!(spec.args, ["--hide-claude-auth"]);
        assert_eq!(spec.billing, AcpBilling::Subscription);

        let bin_dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = bin_dir.path().join("claude-agent-acp");
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(windows)]
        std::fs::write(bin_dir.path().join("claude-agent-acp.exe"), b"").unwrap();
        let specs = cfg.acp_server_specs_in_path(Some(bin_dir.path().as_os_str()));
        assert_eq!(specs.len(), 1, "{specs:?}");
        assert_eq!(specs[0].name, "claude-acp");
        assert_eq!(specs[0].command, "claude-agent-acp");
        assert_eq!(specs[0].args, ["--hide-claude-auth"]);
        assert_eq!(specs[0].billing, AcpBilling::Subscription);

        // An override does not make a preset that is not installed appear.
        assert!(cfg.acp_server_specs_in_path(None).is_empty());

        // An entry with `command` still replaces the preset.
        let fc: FileConfig = toml::from_str(
            "[providers.claude-acp]\nkind = \"acp\"\ncommand = \"/opt/claude-acp\"\n",
        )
        .unwrap();
        assert!(fc.validate(true).is_empty());
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        let resolved = cfg.resolve_provider("claude-acp").expect("resolves");
        assert_eq!(resolved.kind, ResolvedProviderKind::Custom);
        let spec = resolved.acp.expect("ACP spec");
        assert_eq!(spec.command, "/opt/claude-acp");
        assert_eq!(
            spec.billing,
            crate::acp::PROVISIONAL_ACP_BILLING,
            "a replacement is a custom provider, without the preset's default"
        );
        let specs = cfg.acp_server_specs_in_path(Some(bin_dir.path().as_os_str()));
        assert_eq!(specs.len(), 1, "{specs:?}");
        assert_eq!(specs[0].command, "/opt/claude-acp");
    }
}

fn valid_hub_config() -> HubConfig {
    let key = crate::messaging::InstallKey::generate();
    HubConfig {
        addr: Some("hub.tailnet.ts.net:9877".to_string()),
        public_key: Some(key.public_key_b64()),
        noise_public_key: Some(key.noise_keypair().public_key_b64()),
        ..HubConfig::default()
    }
}

#[test]
fn hub_config_validate_accepts_valid_hosts_ipv4_bracketed_ipv6_and_ports() {
    let base = valid_hub_config();
    for addr in [
        "hub.tailnet.ts.net:9877",
        "127.0.0.1:45850",
        "[fd7a::1]:45850",
        "[fd7a:0::1]:1",
        "example.com:65535",
    ] {
        let cfg = HubConfig {
            addr: Some(addr.to_string()),
            ..base.clone()
        };
        assert!(cfg.validate().is_empty(), "{addr:?}: {:?}", cfg.validate());
    }
}

#[test]
fn hub_config_validate_rejects_invalid_hub_addr_with_shared_reason() {
    let base = valid_hub_config();
    let missing_port = format!(
        "hub.addr = {:?} is invalid; missing a port; expected \"host:port\" with port 1..=65535 (e.g. \"hub.tailnet.ts.net:9877\")",
        "hub.tailnet.ts.net"
    );
    for (addr, needle) in [
        ("", "must not be empty"),
        ("   ", "whitespace"),
        ("http://hub:9877", "scheme"),
        ("hub:9877/api", "path"),
        ("hub:9877?x=1", "path"),
        ("hub:9877#frag", "path"),
        ("user@hub:9877", "userinfo"),
        ("hub :9877", "whitespace"),
        ("hub:9877\n", "whitespace"),
        ("fd7a::1:45850", "bracket IPv6 addresses"),
        ("hub\":9877", "invalid character"),
        ("a\\b:9877", "invalid character"),
        ("%2f:9877", "invalid character"),
        ("..:9877", "empty label"),
        ("-:9877", "hyphen"),
        ("hub.tailnet.ts.net", "missing a port"),
        ("hub:0", "range"),
        ("hub:65536", "range"),
        ("hub:abc", "numeric"),
    ] {
        let cfg = HubConfig {
            addr: Some(addr.to_string()),
            ..base.clone()
        };
        let errors = cfg.validate();
        assert_eq!(errors.len(), 1, "{addr:?}: {errors:?}");
        let prefix = format!("hub.addr = {addr:?} is invalid; ");
        assert!(errors[0].starts_with(&prefix), "{addr:?}: {}", errors[0]);
        assert!(errors[0].contains(needle), "{addr:?}: {}", errors[0]);
        if addr == "hub.tailnet.ts.net" {
            assert_eq!(errors[0], missing_port);
        }
    }
}

/// An absolute state dir of this platform: Windows wants a drive.
const ABSOLUTE_STATE_DIR: &str = if cfg!(windows) {
    "C:/var/lib/hrdr-hub"
} else {
    "/var/lib/hrdr-hub"
};

#[test]
fn hub_config_validate_accepts_server_only_settings_without_node_client_keys() {
    let cfg = HubConfig {
        node_listen_addr: Some("127.0.0.1:45850".to_string()),
        http_listen_addr: Some("0.0.0.0:45851".to_string()),
        advertise_addr: Some("[fd7a::1]:45850".to_string()),
        token_file: Some("/etc/hrdr/hub-token".to_string()),
        state_dir: Some(ABSOLUTE_STATE_DIR.into()),
        allow_insecure_http: true,
        ..HubConfig::default()
    };
    assert!(cfg.validate().is_empty(), "{:?}", cfg.validate());

    let tailscale = HubConfig {
        tailscale_auth: true,
        tailscale_user: Some("alice@example.com".to_string()),
        ..HubConfig::default()
    };
    assert!(
        tailscale.validate().is_empty(),
        "{:?}",
        tailscale.validate()
    );

    let any_user = HubConfig {
        tailscale_auth: true,
        allow_any_tailscale_user: true,
        ..HubConfig::default()
    };
    assert!(any_user.validate().is_empty(), "{:?}", any_user.validate());
}

#[test]
fn hub_config_validate_rejects_invalid_server_values_and_contradictory_auth() {
    for (cfg, needle) in [
        (
            HubConfig {
                node_listen_addr: Some("not-an-addr".to_string()),
                ..HubConfig::default()
            },
            "hub.node_listen_addr",
        ),
        (
            HubConfig {
                http_listen_addr: Some("127.0.0.1".to_string()),
                ..HubConfig::default()
            },
            "hub.http_listen_addr",
        ),
        (
            HubConfig {
                advertise_addr: Some("http://hub:9877".to_string()),
                ..HubConfig::default()
            },
            "hub.advertise_addr",
        ),
        (
            HubConfig {
                token_file: Some("   ".to_string()),
                ..HubConfig::default()
            },
            "hub.token_file must not be empty",
        ),
        (
            HubConfig {
                state_dir: Some("hub-state".into()),
                ..HubConfig::default()
            },
            "hub.state_dir",
        ),
        (
            HubConfig {
                tailscale_auth: true,
                tailscale_user: Some("  ".to_string()),
                ..HubConfig::default()
            },
            "hub.tailscale_user must not be empty",
        ),
        (
            HubConfig {
                tailscale_user: Some("alice@example.com".to_string()),
                ..HubConfig::default()
            },
            "hub.tailscale_user requires hub.tailscale_auth = true",
        ),
        (
            HubConfig {
                allow_any_tailscale_user: true,
                ..HubConfig::default()
            },
            "hub.allow_any_tailscale_user requires hub.tailscale_auth = true",
        ),
        (
            HubConfig {
                tailscale_auth: true,
                allow_any_tailscale_user: true,
                tailscale_user: Some("alice@example.com".to_string()),
                ..HubConfig::default()
            },
            "hub.allow_any_tailscale_user conflicts with hub.tailscale_user",
        ),
        (
            HubConfig {
                tailscale_auth: true,
                allow_insecure_http: true,
                ..HubConfig::default()
            },
            "hub.allow_insecure_http conflicts with hub.tailscale_auth",
        ),
        (
            HubConfig {
                tailscale_auth: true,
                token_file: Some("/etc/hrdr/hub-token".to_string()),
                ..HubConfig::default()
            },
            "hub.token_file conflicts with hub.tailscale_auth",
        ),
    ] {
        let errors = cfg.validate();
        assert!(!errors.is_empty(), "{cfg:?} must be refused");
        assert!(
            errors.iter().any(|e| e.contains(needle)),
            "{cfg:?}: {errors:?}"
        );
    }
}

#[test]
fn hub_config_reads_server_keys_from_toml_and_refuses_unknown_and_secret_keys() {
    let fc: FileConfig = toml::from_str(&format!(
        "[hub]\nnode_listen_addr = \"127.0.0.1:45850\"\nhttp_listen_addr = \"127.0.0.1:45851\"\nadvertise_addr = \"hub.example:45850\"\ntoken_file = \"/etc/hrdr/hub-token\"\nstate_dir = \"{ABSOLUTE_STATE_DIR}\"\nallow_insecure_http = true\n",
    ))
    .expect("parse [hub] serving keys");
    let hub = fc.hub.expect("hub table parsed");
    assert_eq!(hub.node_listen_addr.as_deref(), Some("127.0.0.1:45850"));
    assert_eq!(hub.http_listen_addr.as_deref(), Some("127.0.0.1:45851"));
    assert_eq!(hub.advertise_addr.as_deref(), Some("hub.example:45850"));
    assert_eq!(hub.token_file.as_deref(), Some("/etc/hrdr/hub-token"));
    assert_eq!(
        hub.state_dir.as_deref(),
        Some(std::path::Path::new(ABSOLUTE_STATE_DIR))
    );
    assert!(hub.allow_insecure_http);
    assert!(hub.validate().is_empty(), "{:?}", hub.validate());

    // An unknown key and a bearer-token key are refused by the strict table.
    assert!(toml::from_str::<FileConfig>("[hub]\nlistn_addr = \"127.0.0.1:45850\"\n").is_err());
    assert!(toml::from_str::<FileConfig>("[hub]\ntoken = \"a-bearer-token\"\n").is_err());
}

#[test]
fn hrdr_hub_addr_env_uses_shared_validation_and_clears_on_empty() {
    let (_, setter) = ENV_SETTERS
        .iter()
        .find(|(name, _)| *name == "HRDR_HUB_ADDR")
        .expect("HRDR_HUB_ADDR registered in ENV_SETTERS");
    let mut cfg = AgentConfig::default();
    setter(&mut cfg, "  hub.tailnet.ts.net:9877  ").unwrap();
    assert_eq!(cfg.hub.addr.as_deref(), Some("hub.tailnet.ts.net:9877"));

    setter(&mut cfg, "[fd7a:0::1]:45850").unwrap();
    assert_eq!(cfg.hub.addr.as_deref(), Some("[fd7a::1]:45850"));

    for bad in [
        "hub.tailnet.ts.net",
        "http://hub:9877",
        "fd7a::1:45850",
        "hub:0",
        "hub:abc",
        "hub tailnet:9877",
    ] {
        assert!(setter(&mut cfg, bad).is_err(), "{bad:?} must be rejected");
        assert_eq!(
            cfg.hub.addr.as_deref(),
            Some("[fd7a::1]:45850"),
            "failed env update must not clobber the previous value"
        );
    }

    setter(&mut cfg, "   ").unwrap();
    assert_eq!(cfg.hub.addr, None);
}

#[test]
fn default_tool_round_limit_leaves_room_for_long_work() {
    assert_eq!(AgentConfig::default().max_steps, 1_000);
}

/// The caps follow the standard precedence: flag > env > config file >
/// default. (The flag is applied by the binary, after this.)
#[test]
fn subagent_caps_read_from_config_and_env() {
    // Defaults: both caps unset (writers still one per working tree).
    let cfg = AgentConfig::default();
    assert_eq!(cfg.max_readonly_subagents, None);
    assert_eq!(cfg.max_write_subagents, None);

    // Config file.
    let mut cfg = AgentConfig::default();
    cfg.apply_file(FileConfig {
        max_readonly_subagents: Some(9),
        max_write_subagents: Some(3),
        ..Default::default()
    });
    assert_eq!(cfg.max_readonly_subagents, Some(9));
    assert_eq!(cfg.max_write_subagents, Some(3));

    // Env overrides the file: both vars are in ENV_SETTERS.
    let setter = |name: &str| {
        ENV_SETTERS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, f)| *f)
            .unwrap_or_else(|| panic!("{name} is not wired into ENV_SETTERS"))
    };
    setter("HRDR_MAX_READONLY_SUBAGENTS")(&mut cfg, "7").unwrap();
    setter("HRDR_MAX_WRITE_SUBAGENTS")(&mut cfg, "1").unwrap();
    assert_eq!(cfg.max_readonly_subagents, Some(7));
    assert_eq!(cfg.max_write_subagents, Some(1));

    // Junk is reported rather than zeroing the cap.
    assert!(setter("HRDR_MAX_READONLY_SUBAGENTS")(&mut cfg, "lots").is_err());
    assert_eq!(
        cfg.max_readonly_subagents,
        Some(7),
        "unparseable value left it alone"
    );
    assert!(setter("HRDR_MAX_WRITE_SUBAGENTS")(&mut cfg, "lots").is_err());
    assert_eq!(
        cfg.max_write_subagents,
        Some(1),
        "unparseable value left it alone"
    );
}

/// …and the parser has no field for it either: `FileConfig` cannot carry an
/// endpoint, so no code path can pick one up even if the refusal were bypassed.
/// A `[providers.*]` one still resolves, and `myserver://qwen` talks to it.
#[test]
fn only_a_provider_table_can_name_an_endpoint() {
    let fc: FileConfig = toml::from_str(
        "model = \"myserver://qwen\"\n\n[providers.myserver]\nbase_url = \"http://localhost:1234/v1\"\n",
    )
    .unwrap();
    let mut cfg = AgentConfig::default();
    cfg.apply_file(fc);
    // Untouched by the file: the endpoint is derived from the identity's provider.
    assert_eq!(cfg.base_url, DEFAULT_BASE_URL);

    let resolved = resolve(&"myserver://qwen".parse().unwrap(), &cfg, None).unwrap();
    assert_eq!(resolved.base_url(), "http://localhost:1234/v1");
    assert_eq!(resolved.reference().model(), "qwen");
}

// ---- config validation ----

/// Zero sub-agent caps, zero tool-output limits, and zero context/output
/// token counts are nonsense in a config file: each is a named hard error.
#[test]
fn file_config_rejects_nonsense_zero_boundaries() {
    let fc = FileConfig {
        max_readonly_subagents: Some(0),
        max_write_subagents: Some(0),
        context_window: Some(0),
        max_tokens: Some(0),
        max_attachment_bytes: Some(0),
        tool_output: Some(ToolOutputConfig {
            max_lines: Some(0),
            max_bytes: Some(0),
        }),
        ..Default::default()
    };
    let errors = fc.validate(true);
    for field in [
        "max_readonly_subagents",
        "max_write_subagents",
        "context_window",
        "max_tokens",
        "max_attachment_bytes",
        "tool_output.max_lines",
        "tool_output.max_bytes",
    ] {
        assert!(
            errors
                .iter()
                .any(|e| e.contains(field) && e.contains("= 0")),
            "expected a diagnostic naming {field}; got {errors:?}"
        );
    }
    // Every problem is reported together — not first-error-wins.
    assert_eq!(errors.len(), 7, "{errors:?}");
}

/// Valid file values (including the documented `request_timeout = 0`,
/// `stream_ttfb_timeout_secs = 0`, `stream_idle_timeout_secs = 0` and a
/// zero compaction reserve) produce no boundary error.
#[test]
fn file_config_accepts_valid_and_documented_sentinels() {
    let fc = FileConfig {
        max_readonly_subagents: Some(3),
        request_timeout: Some(0), // documented: disables the connect timeout
        stream_ttfb_timeout_secs: Some(0), // documented: disables the TTFB timeout
        stream_idle_timeout_secs: Some(0), // documented: disables the idle timeout
        compaction_reserved: Some(0), // valid: no reserve buffer
        ..Default::default()
    };
    assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
}

/// Both stream timeout keys walk the whole precedence ladder (default → file
/// → env), accept `0` as a documented disable sentinel, and warn on garbage
/// or negative env values without clobbering the resolved value.
#[test]
fn stream_timeouts_walk_default_then_config_then_env() {
    const TTFB_VAR: &str = "HRDR_STREAM_TTFB_TIMEOUT_SECS";
    const IDLE_VAR: &str = "HRDR_STREAM_IDLE_TIMEOUT_SECS";
    let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let previous_ttfb = std::env::var_os(TTFB_VAR);
    let previous_idle = std::env::var_os(IDLE_VAR);
    // SAFETY: serialized by ENV_LOCK for this module's vars.
    unsafe {
        std::env::remove_var(TTFB_VAR);
        std::env::remove_var(IDLE_VAR);
    }

    let mut cfg = AgentConfig::default();
    assert_eq!(DEFAULT_STREAM_TTFB_TIMEOUT_SECS, 120);
    assert_eq!(DEFAULT_STREAM_IDLE_TIMEOUT_SECS, 60);
    assert_eq!(cfg.stream_ttfb_timeout_secs, Some(120));
    assert_eq!(cfg.stream_idle_timeout_secs, Some(60));
    assert_eq!(cfg.request_timeout, Some(300));

    // Rung 2 — config.toml layers over defaults, and `0` validates cleanly.
    let fc: FileConfig =
        toml::from_str("stream_ttfb_timeout_secs = 45\nstream_idle_timeout_secs = 15\n").unwrap();
    assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
    cfg.apply_file(fc);
    assert_eq!(cfg.stream_ttfb_timeout_secs, Some(45));
    assert_eq!(cfg.stream_idle_timeout_secs, Some(15));

    let fc: FileConfig =
        toml::from_str("stream_ttfb_timeout_secs = 0\nstream_idle_timeout_secs = 0\n").unwrap();
    assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
    cfg.apply_file(fc);
    assert!(cfg.validate_semantics().is_empty());
    assert_eq!(cfg.stream_ttfb_timeout_secs, Some(0));
    assert_eq!(cfg.stream_idle_timeout_secs, Some(0));

    // Rung 3 — env overrides file, including `0` disabling a non-zero file value.
    unsafe {
        std::env::set_var(TTFB_VAR, "90");
        std::env::set_var(IDLE_VAR, "0");
    }
    assert!(cfg.apply_env().is_empty());
    assert_eq!(cfg.stream_ttfb_timeout_secs, Some(90));
    assert_eq!(cfg.stream_idle_timeout_secs, Some(0));

    // Garbage and negative env values warn by name and keep the current value.
    unsafe {
        std::env::set_var(TTFB_VAR, "soon");
        std::env::set_var(IDLE_VAR, "-5");
    }
    let warnings = cfg.apply_env();
    assert!(
        warnings.iter().any(|w| w.contains(TTFB_VAR)),
        "{warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.contains(IDLE_VAR)),
        "{warnings:?}"
    );
    assert_eq!(cfg.stream_ttfb_timeout_secs, Some(90));
    assert_eq!(cfg.stream_idle_timeout_secs, Some(0));

    // SAFETY: restore whatever the test process started with.
    unsafe {
        match previous_ttfb {
            Some(v) => std::env::set_var(TTFB_VAR, v),
            None => std::env::remove_var(TTFB_VAR),
        }
        match previous_idle {
            Some(v) => std::env::set_var(IDLE_VAR, v),
            None => std::env::remove_var(IDLE_VAR),
        }
    }
}

/// A context window that cannot fit its compaction reserve is a semantic
/// error naming both values.
#[test]
fn context_window_smaller_than_compaction_reserve_is_reported() {
    let cfg = AgentConfig {
        context_window: Some(10_000),
        compaction_reserved: 16_384, // exceeds the window
        ..AgentConfig::default()
    };
    let errors = cfg.validate_semantics();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("compaction_reserved") && e.contains("10000")),
        "{errors:?}"
    );
    // An unset window defers the check (it is derived/probed later).
    let none = AgentConfig {
        context_window: None,
        compaction_reserved: u32::MAX,
        ..AgentConfig::default()
    };
    assert!(none.validate_semantics().is_empty());
}

/// `goal_nudge_timeout_secs` walks the whole ladder in one pass: the shipped
/// 30-minute default, then `config.toml`, then
/// `$HRDR_GOAL_NUDGE_TIMEOUT_SECS` over the file — and `0` is the documented
/// "disable mid-turn reminders" sentinel, accepted by both the file and the
/// env var.
#[test]
fn goal_nudge_timeout_walks_default_then_config_then_env() {
    const VAR: &str = "HRDR_GOAL_NUDGE_TIMEOUT_SECS";
    let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let previous = std::env::var_os(VAR);
    // SAFETY: the lock serializes the tests that mutate or read this
    // module's variables. Under nextest's process-per-test model that makes
    // it airtight; under plain `cargo test` another module's
    // `AgentConfig::load_diagnosed()` can still call `apply_env()` and read
    // VAR without taking the lock (as with the other env tests here).
    unsafe { std::env::remove_var(VAR) };
    let warning_for = |warnings: Vec<String>| -> Option<String> {
        warnings.into_iter().find(|w| w.contains(VAR))
    };

    // Rung 1 — nothing set: the shipped 30-minute default.
    assert_eq!(DEFAULT_GOAL_NUDGE_TIMEOUT_SECS, 1800);
    let mut cfg = AgentConfig::default();
    assert_eq!(cfg.goal_nudge_timeout_secs, Some(1800));

    // Rung 2 — config.toml, and `0` accepted as the documented sentinel.
    let fc: FileConfig = toml::from_str("goal_nudge_timeout_secs = 60\n").unwrap();
    assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
    cfg.apply_file(fc);
    assert_eq!(cfg.goal_nudge_timeout_secs, Some(60));
    let fc: FileConfig = toml::from_str("goal_nudge_timeout_secs = 0\n").unwrap();
    assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
    cfg.apply_file(fc);
    assert_eq!(cfg.goal_nudge_timeout_secs, Some(0));

    // Rung 3 — the env var, over the file.
    unsafe { std::env::set_var(VAR, "45") };
    assert_eq!(warning_for(cfg.apply_env()), None);
    assert_eq!(cfg.goal_nudge_timeout_secs, Some(45));

    // `0` from the env is the same documented sentinel.
    unsafe { std::env::set_var(VAR, "0") };
    assert_eq!(warning_for(cfg.apply_env()), None);
    assert_eq!(cfg.goal_nudge_timeout_secs, Some(0));

    // Not a number: warned about by name, and the value already resolved
    // stays — an env typo must not brick a session.
    unsafe { std::env::set_var(VAR, "soon") };
    let warning = warning_for(cfg.apply_env()).expect("an unparseable value must warn");
    assert!(
        warning.contains("\"soon\"")
            && warning.contains("expected a whole number of seconds (0 disables)")
            && warning.contains("keeping the current value"),
        "{warning}"
    );
    assert_eq!(
        cfg.goal_nudge_timeout_secs,
        Some(0),
        "an unparseable value keeps the current one"
    );

    match previous {
        Some(v) => unsafe { std::env::set_var(VAR, v) },
        None => unsafe { std::env::remove_var(VAR) },
    }
}

/// `memory_nudge_timeout_secs` walks the whole ladder in one pass: the shipped
/// 30-minute default, then `config.toml`, then
/// `$HRDR_MEMORY_NUDGE_TIMEOUT_SECS` over the file — and `0` is the documented
/// "disable mid-turn memory reminders" sentinel, accepted by both the file and
/// the env var.
#[test]
fn memory_nudge_timeout_walks_default_then_config_then_env() {
    const VAR: &str = "HRDR_MEMORY_NUDGE_TIMEOUT_SECS";
    let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let previous = std::env::var_os(VAR);
    // SAFETY: the lock serializes the tests that mutate or read this
    // module's variables. Under nextest's process-per-test model that makes
    // it airtight; under plain `cargo test` another module's
    // `AgentConfig::load_diagnosed()` can still call `apply_env()` and read
    // VAR without taking the lock (as with the other env tests here).
    unsafe { std::env::remove_var(VAR) };
    let warning_for = |warnings: Vec<String>| -> Option<String> {
        warnings.into_iter().find(|w| w.contains(VAR))
    };

    // Rung 1 — nothing set: the shipped 30-minute default.
    assert_eq!(DEFAULT_MEMORY_NUDGE_TIMEOUT_SECS, 1800);
    let mut cfg = AgentConfig::default();
    assert_eq!(cfg.memory_nudge_timeout_secs, Some(1800));

    // Rung 2 — config.toml, and `0` accepted as the documented sentinel.
    let fc: FileConfig = toml::from_str("memory_nudge_timeout_secs = 60\n").unwrap();
    assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
    cfg.apply_file(fc);
    assert_eq!(cfg.memory_nudge_timeout_secs, Some(60));
    let fc: FileConfig = toml::from_str("memory_nudge_timeout_secs = 0\n").unwrap();
    assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
    cfg.apply_file(fc);
    assert_eq!(cfg.memory_nudge_timeout_secs, Some(0));

    // Rung 3 — the env var, over the file.
    unsafe { std::env::set_var(VAR, "45") };
    assert_eq!(warning_for(cfg.apply_env()), None);
    assert_eq!(cfg.memory_nudge_timeout_secs, Some(45));

    // `0` from the env is the same documented sentinel.
    unsafe { std::env::set_var(VAR, "0") };
    assert_eq!(warning_for(cfg.apply_env()), None);
    assert_eq!(cfg.memory_nudge_timeout_secs, Some(0));

    // Not a number: warned about by name, and the value already resolved
    // stays — an env typo must not brick a session.
    unsafe { std::env::set_var(VAR, "soon") };
    let warning = warning_for(cfg.apply_env()).expect("an unparseable value must warn");
    assert!(
        warning.contains("\"soon\"")
            && warning.contains("expected a whole number of seconds (0 disables)")
            && warning.contains("keeping the current value"),
        "{warning}"
    );
    assert_eq!(
        cfg.memory_nudge_timeout_secs,
        Some(0),
        "an unparseable value keeps the current one"
    );

    match previous {
        Some(v) => unsafe { std::env::set_var(VAR, v) },
        None => unsafe { std::env::remove_var(VAR) },
    }
}

/// `idle_nudge_timeout_secs` walks the whole ladder in one pass: the shipped
/// 30-minute default, then `config.toml`, then
/// `$HRDR_IDLE_NUDGE_TIMEOUT_SECS` over the file — and `0` is the documented
/// "disable idle nudges" sentinel, accepted by both the file and the env var.
#[test]
fn idle_nudge_timeout_walks_default_then_config_then_env() {
    const VAR: &str = "HRDR_IDLE_NUDGE_TIMEOUT_SECS";
    let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let previous = std::env::var_os(VAR);
    // SAFETY: the lock serializes the tests that mutate or read this
    // module's variables. Under nextest's process-per-test model that makes
    // it airtight; under plain `cargo test` another module's
    // `AgentConfig::load_diagnosed()` can still call `apply_env()` and read
    // VAR without taking the lock (as with the other env tests here).
    unsafe { std::env::remove_var(VAR) };
    let warning_for = |warnings: Vec<String>| -> Option<String> {
        warnings.into_iter().find(|w| w.contains(VAR))
    };

    // Rung 1 — nothing set: the shipped 30-minute default.
    assert_eq!(DEFAULT_IDLE_NUDGE_TIMEOUT_SECS, 1800);
    let mut cfg = AgentConfig::default();
    assert_eq!(cfg.idle_nudge_timeout_secs, Some(1800));

    // Rung 2 — config.toml, and `0` accepted as the documented sentinel.
    let fc: FileConfig = toml::from_str("idle_nudge_timeout_secs = 60\n").unwrap();
    assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
    cfg.apply_file(fc);
    assert_eq!(cfg.idle_nudge_timeout_secs, Some(60));
    let fc: FileConfig = toml::from_str("idle_nudge_timeout_secs = 0\n").unwrap();
    assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
    cfg.apply_file(fc);
    assert_eq!(cfg.idle_nudge_timeout_secs, Some(0));

    // Rung 3 — the env var, over the file.
    unsafe { std::env::set_var(VAR, "45") };
    assert_eq!(warning_for(cfg.apply_env()), None);
    assert_eq!(cfg.idle_nudge_timeout_secs, Some(45));

    // `0` from the env is the same documented sentinel.
    unsafe { std::env::set_var(VAR, "0") };
    assert_eq!(warning_for(cfg.apply_env()), None);
    assert_eq!(cfg.idle_nudge_timeout_secs, Some(0));

    // Not a number: warned about by name, and the value already resolved
    // stays — an env typo must not brick a session.
    unsafe { std::env::set_var(VAR, "soon") };
    let warning = warning_for(cfg.apply_env()).expect("an unparseable value must warn");
    assert!(
        warning.contains("\"soon\"")
            && warning.contains("expected a whole number of seconds (0 disables)")
            && warning.contains("keeping the current value"),
        "{warning}"
    );
    assert_eq!(
        cfg.idle_nudge_timeout_secs,
        Some(0),
        "an unparseable value keeps the current one"
    );

    match previous {
        Some(v) => unsafe { std::env::set_var(VAR, v) },
        None => unsafe { std::env::remove_var(VAR) },
    }
}

/// `max_attachment_bytes` walks the whole ladder in one pass: unset by
/// default (each media type keeps its provider cap), then `config.toml`, then
/// `$HRDR_MAX_ATTACHMENT_BYTES` over the file — and a value the env cannot
/// parse is a **warning** naming the var, leaving the configured number in
/// force. There is no CLI flag on purpose: this is a wire limit of the
/// endpoint, like `max_tokens` / `top_p` / `request_timeout`, none of which
/// have one — the flags are for per-run session shape (sandbox, sub-agent
/// caps, retention).
///
/// `set_var` is process-global, so this holds a lock and restores what it
/// found.
#[test]
fn max_attachment_bytes_walks_default_then_config_then_env() {
    const VAR: &str = "HRDR_MAX_ATTACHMENT_BYTES";
    let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let previous = std::env::var_os(VAR);
    // SAFETY: the lock makes this the only thread touching VAR, and nothing
    // else in the process reads it. Same for every `set_var` below.
    unsafe { std::env::remove_var(VAR) };
    let warning_for = |warnings: Vec<String>| -> Option<String> {
        warnings.into_iter().find(|w| w.contains(VAR))
    };

    // Rung 1 — nothing set: no ceiling of hrdr's own, so `check_attachments`
    // applies each type's provider default.
    let mut cfg = AgentConfig::default();
    assert_eq!(cfg.max_attachment_bytes, None);

    // Rung 2 — config.toml.
    let fc: FileConfig = toml::from_str("max_attachment_bytes = 20000000\n").unwrap();
    assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
    cfg.apply_file(fc);
    assert_eq!(cfg.max_attachment_bytes, Some(20_000_000));

    // Rung 3 — the env var, over the file.
    unsafe { std::env::set_var(VAR, "1500000") };
    assert_eq!(warning_for(cfg.apply_env()), None);
    assert_eq!(cfg.max_attachment_bytes, Some(1_500_000));

    // Not a number: warned about by name, and the value already resolved
    // stays — an env typo must not brick a session.
    unsafe { std::env::set_var(VAR, "5MB") };
    let warning = warning_for(cfg.apply_env()).expect("an unparseable value must warn");
    assert!(
        warning.contains("\"5MB\"")
            && warning.contains("expected a whole number")
            && warning.contains("keeping the current value"),
        "{warning}"
    );
    assert_eq!(cfg.max_attachment_bytes, Some(1_500_000));

    // Zero is refused here too — but as a warning, not the hard error the
    // same value in the file is.
    unsafe { std::env::set_var(VAR, "0") };
    let warning = warning_for(cfg.apply_env()).expect("zero must warn");
    assert!(warning.contains("at least 1"), "{warning}");
    assert_eq!(cfg.max_attachment_bytes, Some(1_500_000));

    // A tiny value is legal, and does mean "effectively no attachments":
    // that is a choice, where `0` reads as a field left unfilled.
    unsafe { std::env::set_var(VAR, "1") };
    assert_eq!(warning_for(cfg.apply_env()), None);
    assert_eq!(cfg.max_attachment_bytes, Some(1));

    match previous {
        Some(v) => unsafe { std::env::set_var(VAR, v) },
        None => unsafe { std::env::remove_var(VAR) },
    }
}

/// The LSP policy walks the same ladder as every other knob: the shipped
/// `off`, then `config.toml`, then the environment — where `$HRDR_LSP` is the
/// legacy on/off toggle, `$HRDR_LSP_MODE` carries a mode (and wins when both
/// are exported, since it is the one that can say `auto`), and
/// `$HRDR_LSP_IDLE_SECS` sets the `auto` window.
#[test]
fn lsp_mode_walks_default_then_config_then_env() {
    const LEGACY: &str = "HRDR_LSP";
    const MODE: &str = "HRDR_LSP_MODE";
    const IDLE: &str = "HRDR_LSP_IDLE_SECS";
    let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let restore: Vec<(&str, Option<std::ffi::OsString>)> = [LEGACY, MODE, IDLE]
        .into_iter()
        .map(|k| (k, std::env::var_os(k)))
        .collect();
    // SAFETY: the lock makes this the only thread touching these vars.
    for key in [LEGACY, MODE, IDLE] {
        unsafe { std::env::remove_var(key) };
    }
    // Matched on the warning's own `$VAR = ` prefix: `HRDR_LSP` is a
    // substring of the two newer names.
    let warning_for = |warnings: Vec<String>, key: &str| -> Option<String> {
        let prefix = format!("${key} = ");
        warnings.into_iter().find(|w| w.starts_with(&prefix))
    };

    // Rung 1 — the shipped default: off, with the five-minute auto window
    // already in place for whoever turns `auto` on.
    let mut cfg = AgentConfig::default();
    assert_eq!(cfg.lsp, LspMode::Off);
    assert_eq!(cfg.lsp_idle_secs, DEFAULT_LSP_IDLE_SECS);

    // Rung 2 — config.toml, in the new spelling.
    let fc: FileConfig = toml::from_str("[lsp]\nmode = \"auto\"\nidle_secs = 60\n").unwrap();
    assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
    cfg.apply_file(fc);
    assert_eq!(cfg.lsp, LspMode::Auto);
    assert_eq!(cfg.lsp_idle_secs, 60);

    // Rung 3 — the legacy toggle: `1` is `on`, `0` is `off`.
    unsafe { std::env::set_var(LEGACY, "1") };
    assert_eq!(warning_for(cfg.apply_env(), LEGACY), None);
    assert_eq!(cfg.lsp, LspMode::On);
    unsafe { std::env::set_var(LEGACY, "0") };
    assert_eq!(warning_for(cfg.apply_env(), LEGACY), None);
    assert_eq!(cfg.lsp, LspMode::Off);

    // Rung 4 — the mode spelling and the idle window, over both.
    unsafe { std::env::set_var(MODE, "auto") };
    unsafe { std::env::set_var(LEGACY, "1") };
    unsafe { std::env::set_var(IDLE, "45") };
    let warnings = cfg.apply_env();
    assert_eq!(warning_for(warnings, LEGACY), None);
    assert_eq!(
        cfg.lsp,
        LspMode::Auto,
        "the mode spelling wins over the legacy toggle"
    );
    assert_eq!(cfg.lsp_idle_secs, 45);
    assert_eq!(
        cfg.lsp_idle_stop(),
        Some(std::time::Duration::from_secs(45)),
        "auto with a window is the one mode that stops its servers"
    );

    // An unparseable mode is a warning that keeps the current value. (The
    // legacy toggle is unset first: with it still exported, a broken mode
    // spelling would fall through to it on the next row.)
    unsafe { std::env::remove_var(LEGACY) };
    unsafe { std::env::set_var(MODE, "sometimes") };
    let warning = warning_for(cfg.apply_env(), MODE).expect("a bad mode must warn");
    assert!(warning.contains("auto"), "{warning}");
    assert_eq!(cfg.lsp, LspMode::Auto);

    // `0` idle is the documented "never stop" sentinel.
    unsafe { std::env::set_var(IDLE, "0") };
    assert_eq!(warning_for(cfg.apply_env(), IDLE), None);
    assert_eq!(cfg.lsp_idle_stop(), None);

    for (key, value) in restore {
        match value {
            Some(v) => unsafe { std::env::set_var(key, v) },
            None => unsafe { std::env::remove_var(key) },
        }
    }
}

/// The diagnostics container separates errors from warnings and renders each
/// group as one multi-line block (or nothing when empty).
#[test]
fn config_diagnostics_partitions_and_renders() {
    let mut d = ConfigDiagnostics::default();
    assert!(d.is_empty());
    assert!(d.error_message().is_none());
    assert!(d.warning_message().is_none());
    d.errors.push("context_window = 0 is invalid".to_string());
    d.errors.push("max_tokens = 0 is invalid".to_string());
    d.warnings
        .push("$HRDR_LSP = \"maybe\": expected a boolean".to_string());
    let err = d.error_message().unwrap();
    assert!(err.contains("context_window = 0"));
    assert!(err.contains("max_tokens = 0"), "{err}");
    let warn = d.warning_message().unwrap();
    assert!(warn.contains("HRDR_LSP"));
    assert!(!d.is_empty());
}

/// The config's `[providers.*]` map is rekeyed by the CANONICAL name at load, so
/// the table lives in the same namespace as every identity that looks into it.
///
/// Without this, `[providers.anthropic]` was a table nothing could ever find: a
/// `ModelRef` folds `anthropic` → `claude` on the way in, and the raw-keyed map
/// had no `claude`. The built-in won, silently, with its own endpoint and key.
#[test]
fn the_providers_map_is_rekeyed_by_the_canonical_name_at_load() {
    let fc: FileConfig = toml::from_str(
        "model = \"anthropic://claude-x\"\n\n\
         [providers.anthropic]\nbase_url = \"http://localhost:9999/v1\"\napi_key = \"my-gateway-key\"\n\n\
         [providers.opencode-go]\nbase_url = \"http://localhost:9998/v1\"\n\n\
         [providers.MyCustom]\nbase_url = \"http://localhost:9997/v1\"\n",
    )
    .unwrap();
    let mut cfg = AgentConfig::default();
    cfg.apply_file(fc);

    let mut keys: Vec<&str> = cfg.providers.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, ["claude", "go", "mycustom"], "keyed canonically");

    // …and the endpoint a `claude://` identity reaches is the user's, not the
    // built-in `https://api.anthropic.com/v1`.
    let resolved = resolve::resolve(&r("claude://claude-x"), &cfg, None).unwrap();
    assert_eq!(resolved.base_url(), "http://localhost:9999/v1");
    assert_eq!(resolved.api_key(), Some("my-gateway-key"));
    assert_eq!(resolved.kind(), ResolvedProviderKind::Custom);
}

/// A config still carrying the dead split keys does not start.
///
/// No migration hint, and no bespoke message: hrdr is pre-1.0 and carries no
/// back-compat, so `provider = …` and a free-floating `base_url = …` are
/// refused as the unknown keys they are, by the same
/// `deny_unknown_fields` that catches a typo. What matters — and what this
/// pins — is that a pair which could DISAGREE about where a request goes is
/// never silently resolved in the user's favour.
#[test]
fn the_dead_two_key_config_forms_are_refused_not_migrated() {
    for dead in [
        // The old top-level selector, beside a model.
        "provider = \"openrouter\"\nmodel = \"deepseek/deepseek-chat\"\n",
        // …and alone.
        "provider = \"zen\"\n",
        // The free-floating endpoint, which relocated whichever provider was
        // in force and took its API key along.
        "base_url = \"http://localhost:1234/v1\"\nmodel = \"qwen3\"\n",
    ] {
        let Err(err) = toml::from_str::<FileConfig>(dead) else {
            panic!("a dead key is refused, not ignored: {dead}");
        };
        assert!(err.to_string().contains("unknown field"), "{dead}: {err}");
    }

    // …and a config in the one-key form parses, `[providers.*]` tables (whose
    // `model` is a BARE id — the provider is the table name, and `base_url`
    // there is a provider DEFINITION, not an override) included.
    assert!(
        toml::from_str::<FileConfig>(
            "model = \"openrouter://deepseek/deepseek-chat\"\n\n\
             [providers.mylocal]\nbase_url = \"http://localhost:9099/v1\"\n\
             model = \"qwen3\"\nremote = false\n\n\
             [[subagent]]\nname = \"implementer\"\nmodel = \"zen://kimi-k2\"\n",
        )
        .is_ok()
    );
    assert!(toml::from_str::<FileConfig>("").is_ok());
}

/// The `[providers.<name>]` table is untouched by all of this: its `model` is a
/// bare id (the provider IS the table name, so a URI there would be redundant),
/// and it is what a `provider://` spec resolves to.
#[test]
fn a_provider_table_still_declares_a_bare_model_id() {
    let fc: FileConfig = toml::from_str(
        "model = \"mylocal://qwen3\"\n\n[providers.mylocal]\n\
         base_url = \"http://localhost:9099/v1\"\nmodel = \"qwen3\"\nremote = false\n",
    )
    .expect("the one-key form parses");
    assert_eq!(fc.model, Some(spec("mylocal://qwen3")));
    assert_eq!(
        fc.providers["mylocal"].model.as_deref(),
        Some("qwen3"),
        "a provider table declares a BARE model id"
    );

    let mut cfg = AgentConfig::default();
    cfg.apply_file(fc);
    // `mylocal://` — the provider, at the model IT declares.
    assert_eq!(
        named_spec_ref(&cfg, Some("mylocal://")).unwrap(),
        Some("mylocal://qwen3".parse().unwrap())
    );
}

/// A `[[subagent]]` profile names the whole identity in one key — a bare id for
/// "a different model on my provider", a URI for "a different provider too".
#[test]
fn a_subagent_profile_deserializes_one_model_key() {
    let fc: FileConfig = toml::from_str(
        "[[subagent]]\nname = \"implementer\"\nmodel = \"openrouter://deepseek/deepseek-chat\"\n\n\
         [[subagent]]\nname = \"cheap\"\nmodel = \"kimi-k2\"\n\n\
         [[subagent]]\nname = \"inherits\"\n",
    )
    .expect("profiles parse");
    assert_eq!(
        fc.subagent[0].model,
        Some(spec("openrouter://deepseek/deepseek-chat"))
    );
    assert_eq!(fc.subagent[1].model, Some(spec("kimi-k2")));
    assert_eq!(fc.subagent[2].model, None, "omitted = inherit");
}

#[test]
fn mcp_safety_config_keys_validate_and_apply() {
    for text in [
        "mcp_max_cost_total = -1.0",
        "mcp_max_cost_total = nan",
        "mcp_max_cost_total = inf",
        "mcp_max_sessions = 0",
        "mcp_linger_secs = 86401",
    ] {
        let fc: FileConfig = toml::from_str(text).expect("parses as a known key");
        let errors = fc.validate(true);
        assert!(!errors.is_empty(), "{text} must be refused");
        let key = text.split_whitespace().next().unwrap();
        assert!(
            errors.iter().any(|error| error.contains(key)),
            "{text}: {errors:?}"
        );
    }
    for text in [
        "mcp_max_cost_total = 0.0",
        "mcp_max_cost_total = 12.5",
        "mcp_max_sessions = 1",
        "mcp_linger_secs = 0",
        "mcp_linger_secs = 86400",
    ] {
        let fc: FileConfig = toml::from_str(text).expect("parses");
        assert!(
            fc.validate(true).is_empty(),
            "{text}: {:?}",
            fc.validate(true)
        );
    }

    let fc: FileConfig =
        toml::from_str("mcp_max_cost_total = 2.5\nmcp_max_sessions = 3\nmcp_linger_secs = 15\n")
            .unwrap();
    let mut cfg = AgentConfig::default();
    cfg.apply_file(fc);
    assert_eq!(cfg.mcp_max_cost_total, Some(2.5));
    assert_eq!(cfg.mcp_max_sessions, Some(3));
    assert_eq!(cfg.mcp_linger_secs, 15);
    assert_eq!(AgentConfig::default().mcp_linger_secs, 60);
}

#[test]
fn mcp_safety_env_setters_apply_and_refuse_bad_values() {
    let find = |name: &str| {
        ENV_SETTERS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, set)| *set)
            .unwrap_or_else(|| panic!("{name} missing from ENV_SETTERS"))
    };
    let cost = find("HRDR_MCP_MAX_COST_TOTAL");
    let sessions = find("HRDR_MCP_MAX_SESSIONS");
    let linger = find("HRDR_MCP_LINGER_SECS");

    let mut cfg = AgentConfig::default();
    cost(&mut cfg, "3.5").unwrap();
    assert_eq!(cfg.mcp_max_cost_total, Some(3.5));
    assert!(cost(&mut cfg, "-1").is_err());
    assert!(cost(&mut cfg, "nan").is_err());
    assert!(cost(&mut cfg, "inf").is_err());
    assert_eq!(cfg.mcp_max_cost_total, Some(3.5));

    sessions(&mut cfg, "4").unwrap();
    assert_eq!(cfg.mcp_max_sessions, Some(4));
    assert!(sessions(&mut cfg, "0").is_err());
    assert!(sessions(&mut cfg, "many").is_err());
    assert_eq!(cfg.mcp_max_sessions, Some(4));

    linger(&mut cfg, "15").unwrap();
    assert_eq!(cfg.mcp_linger_secs, 15);
    linger(&mut cfg, "0").unwrap();
    assert_eq!(cfg.mcp_linger_secs, 0);
    assert!(linger(&mut cfg, "86401").is_err());
    assert!(linger(&mut cfg, "later").is_err());
    assert_eq!(cfg.mcp_linger_secs, 0);
}

#[test]
fn mcp_entries_recursing_into_hrdr_are_detected() {
    let parse = |command: &str, args: &[&str]| -> McpServerConfig {
        let args = format!("{:?}", args);
        let mut fc: FileConfig = toml::from_str(&format!(
            "[[mcp]]\nname = \"test\"\ncommand = {command:?}\nargs = {args}\n"
        ))
        .expect("mcp table parses");
        fc.mcp.remove(0)
    };
    for (command, args) in [
        ("hrdr", vec!["mcp"]),
        ("/usr/local/bin/hrdr", vec!["mcp"]),
        ("hrdr.exe", vec!["--trust", "mcp"]),
        (
            "C:\\Tools\\hrdr.exe",
            vec!["--model", "x", "__session", "serve"],
        ),
        ("hrdr.cmd", vec!["mcp"]),
        ("C:\\Tools\\HRDR.BAT", vec!["--trust", "mcp"]),
        ("HRDR.EXE", vec!["mcp"]),
        ("hrdr", vec!["--sandbox-writable-root", "/tmp", "mcp"]),
        (
            "hrdr",
            vec!["--retention-keep-recent", "5", "__session", "serve"],
        ),
    ] {
        assert!(
            parse(command, &args).invokes_hrdr_mcp(),
            "{command} {args:?} must be filtered"
        );
    }
    for (command, args) in [
        ("hrdr", vec!["run", "hello"]),
        ("hrdr", vec!["__session"]),
        ("npx", vec!["mcp"]),
        ("hrdr-other", vec!["mcp"]),
        ("hrdr", vec!["--trust"]),
        ("hrdr", vec!["--", "mcp"]),
        ("hrdr", vec!["--trust", "--", "mcp"]),
    ] {
        assert!(
            !parse(command, &args).invokes_hrdr_mcp(),
            "{command} {args:?} must not be filtered"
        );
    }
}

#[test]
fn nurture_table_parses_defaults_and_validates_bounds() {
    let mut cfg = AgentConfig::default();
    let fc: FileConfig = toml::from_str(
        "[nurture]\npoll_interval_secs = 30\nmax_targets_per_watch = 4\n\
         max_requests_per_poll = 9\norg_repo_cache_refresh_secs = 600\n\
         owned_repos = [\"me/repo\"]\n",
    )
    .unwrap();
    assert!(fc.validate(true).is_empty());
    cfg.apply_file(fc);
    assert_eq!(cfg.nurture.poll_interval_secs, 30);
    assert_eq!(cfg.nurture.max_targets_per_watch, 4);
    assert_eq!(cfg.nurture.max_requests_per_poll, 9);
    assert_eq!(cfg.nurture.org_repo_cache_refresh_secs, 600);
    assert_eq!(cfg.nurture.owned_repos, vec!["me/repo".to_string()]);

    // An empty table takes every default.
    let empty: FileConfig = toml::from_str("[nurture]\n").unwrap();
    assert_eq!(empty.nurture.clone().unwrap(), NurtureConfig::default());

    // Zeros, an under-minimum request budget and malformed owned repos are
    // hard config-file errors.
    let bad: FileConfig = toml::from_str(
        "[nurture]\npoll_interval_secs = 0\nmax_targets_per_watch = 0\n\
         max_requests_per_poll = 8\norg_repo_cache_refresh_secs = 0\n\
         owned_repos = [\"nope\", \"a/b/c\"]\n",
    )
    .unwrap();
    let errors = bad.validate(true);
    assert_eq!(errors.len(), 6, "{errors:?}");
    for needle in [
        "nurture.poll_interval_secs = 0",
        "nurture.max_targets_per_watch = 0",
        "nurture.max_requests_per_poll = 8",
        "nurture.org_repo_cache_refresh_secs = 0",
        "at least 9 requests",
        "owned_repos entry \"nope\"",
        "owned_repos entry \"a/b/c\"",
    ] {
        assert!(
            errors.iter().any(|error| error.contains(needle)),
            "missing {needle:?} in {errors:?}"
        );
    }

    // Unknown keys in the table are refused by the file parser.
    assert!(toml::from_str::<FileConfig>("[nurture]\nunknown = 1\n").is_err());
}

#[test]
fn nurture_env_setters_apply_and_validate() {
    let find = |name: &str| {
        ENV_SETTERS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, set)| *set)
            .unwrap_or_else(|| panic!("{name} missing from ENV_SETTERS"))
    };
    let mut cfg = AgentConfig::default();
    find("HRDR_NURTURE_POLL_INTERVAL_SECS")(&mut cfg, "15").unwrap();
    find("HRDR_NURTURE_MAX_TARGETS_PER_WATCH")(&mut cfg, "4").unwrap();
    find("HRDR_NURTURE_MAX_REQUESTS_PER_POLL")(&mut cfg, "9").unwrap();
    find("HRDR_NURTURE_ORG_REPO_CACHE_REFRESH_SECS")(&mut cfg, "120").unwrap();
    find("HRDR_NURTURE_OWNED_REPOS")(&mut cfg, "me/one, org/two").unwrap();
    assert_eq!(cfg.nurture.poll_interval_secs, 15);
    assert_eq!(cfg.nurture.max_targets_per_watch, 4);
    assert_eq!(cfg.nurture.max_requests_per_poll, 9);
    assert_eq!(cfg.nurture.org_repo_cache_refresh_secs, 120);
    assert_eq!(
        cfg.nurture.owned_repos,
        vec!["me/one".to_string(), "org/two".to_string()]
    );

    for (name, bad) in [
        ("HRDR_NURTURE_POLL_INTERVAL_SECS", "0"),
        ("HRDR_NURTURE_MAX_TARGETS_PER_WATCH", "0"),
        ("HRDR_NURTURE_ORG_REPO_CACHE_REFRESH_SECS", "0"),
        ("HRDR_NURTURE_OWNED_REPOS", "me/one,bad"),
    ] {
        assert!(find(name)(&mut cfg, bad).is_err(), "{name} refuses {bad:?}");
    }
    let err = find("HRDR_NURTURE_MAX_REQUESTS_PER_POLL")(&mut cfg, "8").unwrap_err();
    assert!(err.contains("at least 9 requests"), "{err}");
    assert_eq!(cfg.nurture.max_requests_per_poll, 9);
    assert_eq!(cfg.nurture.poll_interval_secs, 15);
    assert_eq!(cfg.nurture.owned_repos.len(), 2);
    find("HRDR_NURTURE_OWNED_REPOS")(&mut cfg, "  ").unwrap();
    assert!(cfg.nurture.owned_repos.is_empty());
}
