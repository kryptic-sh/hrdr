//! `hrdr` — herder: an agentic coding harness.
//!
//! No subcommand launches the interactive TUI. `hrdr run <task>` runs a single
//! turn headlessly, streaming to stdout (scriptable, pipeable).
//! `hrdr models` lists available models from the configured endpoint.
//!
//! hrdr talks to any running OpenAI-compatible endpoint; name the model you want
//! as `provider://model` (`--model chatgpt://gpt-5.5`). The endpoint is a property
//! of the PROVIDER — a built-in preset, or a `[providers.<name>]` table in
//! config.toml — so a server of your own is a provider you define, not a flag. It
//! does not manage a model server — start your own (infr, llama.cpp, vLLM, …) or
//! point at a hosted provider.

// Every test in this crate — including one written tomorrow by someone who read none
// of this — runs with `$HOME` and the XDG roots pointed at a throwaway directory. The
// `extern crate` is what links `hrdr-test-support`'s life-before-main ctor into this
// test binary; rustc drops a dependency nothing references, and a dropped ctor is a
// test writing the developer's real sessions. Do not remove it.
#[cfg(test)]
extern crate hrdr_test_support;

mod acp_cli;
mod acp_mcp_proxy;
mod chrome;
mod cli;
mod headless;
mod headless_messaging;
mod hub_cli;
mod logging;
mod mcp_cli;
mod models;
mod peer_cli;
mod relaunch;
#[cfg(windows)]
mod sandbox_exec;
mod session_cli;
mod startup;
mod trust_gate;

/// `hrdr run` exit statuses — the one place the codes live. The docs table in
/// `docs/sessions.md` and `hrdr run --help` both use these classes.
mod run_exit;

use chrome::print_error;
pub(crate) use chrome::{
    chrome_line,
    colour_stderr,
};
use clap::Parser;
use cli::{
    Cli,
    Command,
    LOGO_ART,
    apply_ui_flags,
};
use headless::run_headless;
use hrdr_agent::AgentConfig;
use models::list_models;
use run_exit::{
    RunExitClass,
    emit_run_json_error,
    setup_failure,
};
#[cfg(windows)]
use sandbox_exec::run_sandbox_exec_wrapper;
use startup::{
    StartupPlan,
    plan_startup_failure,
    settle_identity,
    startup_checks,
};
use std::ffi::OsString;
use trust_gate::{
    TrustFlag,
    TrustGate,
    trust_flag_usage_error,
    trust_gate,
    trust_gate_mode_for_cli,
};

/// Internal startup variable naming the exact session a rebirth relaunch must
/// resume. Read and stripped at the top of `main` before the Tokio runtime is
/// built, so it never reaches an agent's children.
const REBIRTH_SESSION_ENV: &str = "HRDR_REBIRTH_SESSION";

/// Read and consume the rebirth target through injectable env operations, so
/// tests can prove the variable is read and stripped without touching the
/// process environment. A present but blank value is returned as an empty
/// string rather than treated as absent, so an explicit restart target never
/// silently falls back to a fresh session.
fn take_rebirth_session_with(
    read: impl FnOnce(&str) -> Option<std::ffi::OsString>,
    remove: impl FnOnce(&str),
) -> Option<String> {
    let raw = read(REBIRTH_SESSION_ENV)?;
    remove(REBIRTH_SESSION_ENV);
    Some(raw.to_string_lossy().trim().to_string())
}

fn take_rebirth_session_env() -> Option<String> {
    take_rebirth_session_with(
        |name| std::env::var_os(name),
        |name| {
            // SAFETY: called at the top of `main` before the Tokio runtime is
            // built and before any other thread exists, so no concurrent
            // environment access can race this removal.
            unsafe { std::env::remove_var(name) };
        },
    )
}

fn main() -> std::process::ExitCode {
    // Before anything else, including the tracing subscriber and clap: this
    // process may be a confinement wrapper rather than an hrdr session.
    #[cfg(windows)]
    if let Some(result) = run_sandbox_exec_wrapper() {
        // Exit here, with the child's own code: the wrapper must not fall through
        // into a session. `process::exit` keeps the full-width Windows code.
        std::process::exit(result.unwrap_or_else(|error| {
            print_error(&error);
            i32::from(run_exit::OTHER)
        }));
    }

    // Single-threaded startup: capture the launch command line once (a rebirth
    // relaunch rebuilds its argv from these exact words), and consume and strip
    // the rebirth target before the runtime and any worker thread exists.
    let launch_argv: Vec<OsString> = std::env::args_os().collect();
    let rebirth_target = take_rebirth_session_env();

    // Parse the CLI and handle synchronous exits before building the Tokio
    // runtime so clap's large debug frames do not stack with `Runtime::block_on`
    // and the async state machine on Windows's 1 MiB default main-thread stack.
    let cli = Cli::parse_from(&launch_argv);
    if matches!(cli.command, Some(Command::Mcp { .. }))
        && let Some(error) =
            mcp_cli::nested_mcp_refusal(std::env::var_os(hrdr_agent::MCP_SESSION_ENV))
    {
        print_error(&error);
        return std::process::ExitCode::from(run_exit::USAGE);
    }
    // Clap checks `conflicts_with` per subcommand level and then propagates the
    // global flags, so both trust flags across levels — and either flag on the
    // commands that run no session — are refused here as clap's own usage error
    // before anything else runs.
    if let Some(error) = trust_flag_usage_error(&cli) {
        error.exit();
    }

    if cli.build_info {
        println!("version: {}", env!("CARGO_PKG_VERSION"));
        println!("commit: {}", env!("HRDR_BUILD_COMMIT"));
        println!("target: {}", env!("HRDR_BUILD_TARGET"));
        println!("source: {}", env!("HRDR_BUILD_SOURCE_STATE"));
        return std::process::ExitCode::SUCCESS;
    }

    // Packaging helpers (hidden): emit completions / man page and exit.
    if let Some(shell) = cli.completions {
        use clap::CommandFactory;
        shell.generate(&mut Cli::command());
        return std::process::ExitCode::SUCCESS;
    }
    if cli.man {
        use clap::CommandFactory;
        if let Err(error) = clap_mangen::Man::new(Cli::command()).render(&mut std::io::stdout()) {
            print_error(&error);
            return std::process::ExitCode::from(run_exit::OTHER);
        }
        return std::process::ExitCode::SUCCESS;
    }

    // Diagnostics: the TUI owns the alternate screen, so its subscriber writes
    // to a rotated state-directory file (and the ring `/errors` reads) instead
    // of stderr. The headless commands keep the stderr sink unchanged; only the
    // ring is shared (`logging`).
    let _log_guard = logging::init(cli.command.is_none());

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            print_error(&error);
            return std::process::ExitCode::from(run_exit::OTHER);
        }
    };
    // Box the root and subcommand futures so the debug state machine stays off
    // the main thread's 1 MiB stack on Windows.
    let code = runtime.block_on(box_future(|| run_main(cli, rebirth_target, &launch_argv)));
    // A token refresh cut off by the runtime's end can lose the rotated token.
    runtime.block_on(hrdr_agent::wait_for_chatgpt_refreshes());
    std::process::ExitCode::from(code)
}

/// Construct and pin a future inside its own stack frame so debug builds do
/// not accumulate every subcommand's temporary future inside `run_main`.
#[inline(never)]
fn box_future<F>(build: impl FnOnce() -> F) -> std::pin::Pin<Box<F>>
where
    F: std::future::Future,
{
    Box::pin(build())
}

async fn run_main(cli: Cli, rebirth_target: Option<String>, launch_argv: &[OsString]) -> u8 {
    let forwarded_config_args = cli.forwarded_config_args();
    let is_run = matches!(&cli.command, Some(Command::Run { .. }));
    let run_json = matches!(&cli.command, Some(Command::Run { json: true, .. }));

    // Central remote-control hub (`hrdr hub`) and cross-harness peer messaging
    // subcommands (`hrdr __peer ...`) run without LLM provider setup.
    if let Some(Command::Hub(args)) = cli.command {
        return match box_future(|| hub_cli::run(args)).await {
            Ok(()) => 0,
            Err(error) => {
                print_error(&error);
                run_exit::OTHER
            }
        };
    }
    if let Some(Command::Peer(args)) = cli.command {
        return match box_future(|| peer_cli::run(args)).await {
            Ok(()) => 0,
            Err(error) => {
                print_error(&error);
                run_exit::OTHER
            }
        };
    }
    if let Some(Command::AcpMcpProxy) = cli.command {
        return match box_future(acp_mcp_proxy::run).await {
            Ok(()) => 0,
            Err(error) => {
                print_error(&error);
                run_exit::OTHER
            }
        };
    }

    // A config still written in the old two-key form (`provider = …` beside
    // `model = …`) is refused outright: the pair could always disagree, and picking
    // one of a contradictory pair on the user's behalf is the whole class of bug
    // this design removes. Sessions migrate silently; config does not.
    if let Err(error) = hrdr_agent::check_config_compat() {
        if run_json {
            emit_run_json_error(RunExitClass::Config, &format!("{error:#}"));
        }
        eprintln!("{error}");
        return if is_run {
            run_exit::CONFIG
        } else {
            // Non-`run` refusals keep clap's usage code (2), as before.
            run_exit::USAGE
        };
    }

    // Precedence: CLI flag > env var > config file > built-in default. Display
    // knobs live in UiConfig (hrdr-app); model/endpoint/loop knobs in
    // AgentConfig (hrdr-agent) — both read the same config.toml + HRDR_* vars.
    let (mut config, config_diags) = AgentConfig::load_diagnosed();
    let (mut ui, ui_warnings) = hrdr_app::UiConfig::load_diagnosed();

    // Config-file values out of range or incompatible are hard errors, listed
    // together (accumulated, not first-error-wins) like the legacy-form refusal
    // above: refuse to start rather than silently substitute a default for a
    // value the user wrote. Env-var and UI-enum problems are warnings — carried
    // to `config_warnings` below and surfaced without stopping.
    if let Some(msg) = config_diags.error_message() {
        if run_json {
            emit_run_json_error(RunExitClass::Config, &msg);
        }
        eprintln!("{msg}");
        return if is_run {
            run_exit::CONFIG
        } else {
            // Non-`run` refusals keep clap's usage code (2), as before.
            run_exit::USAGE
        };
    }
    let mut config_warnings: Vec<String> = config_diags
        .warnings
        .into_iter()
        .chain(ui_warnings)
        .collect();
    // The display flags (`--icons`, `--glyph-mode`, `--color`, …) land in
    // `UiConfig` before anything reads it, and their unknown values join the
    // loader's warnings here: `validate` ran before any flag existed, so nothing
    // else would report them. This reaches the headless paths' stderr; the TUI's
    // startup notice validates the same flag-applied config, so it warns too.
    let (ui_overrides, ui_flag_warnings) = apply_ui_flags(&mut ui, &cli);
    config_warnings.extend(ui_flag_warnings);

    // Surface non-fatal config warnings. On the headless / models paths stderr
    // is the only channel, so print here — the display flags' own warnings
    // included; printing before the trust gate means a refusal or notice does
    // not hide a mistyped option. The TUI shows a startup notice instead
    // (`hrdr_app::startup_config_warning`, so don't double-report), and it
    // validates the flag-applied config it is handed, so the flag warnings are
    // in it too.
    if cli.command.is_some() {
        for w in &config_warnings {
            eprintln!("hrdr: {w}");
        }
    }

    // Built-in skill bundles are embedded in the binary; extract them before any
    // frontend discovers skills. Owner-only, fingerprint-guarded and idempotent
    // while the binary's copy is unchanged (local edits to the extracted copy are
    // kept), so ordinary skill discovery finds them already in place.
    if let Err(error) = hrdr_agent::extract_builtin_skills() {
        eprintln!("hrdr: warning: built-in skills could not be extracted: {error}");
    }

    // Parse `--sandbox` before the trust decision so a mistyped value's warning
    // precedes a refusal, and `explicit_jail` sees the parsed mode. Its valid
    // value is applied before `--agent` and recorded in `sandbox_flag`: an
    // explicit sandbox flag overrides a profile's declared mode (for every
    // profile except built-in `prisoner`), while without a flag `jail` from
    // config or environment holds against the declaration.
    let cli_sandbox = match cli.sandbox.as_deref() {
        Some(s) => match s.parse::<hrdr_tools::SandboxMode>() {
            Ok(m) => Some(m),
            Err(e) => {
                eprintln!("warning: --sandbox: {e} — ignoring it");
                None
            }
        },
        None => None,
    };
    // The sandbox mode a command-line flag put in force, if any. A mistyped
    // `--sandbox` is not in force (its warning already said it was ignored).
    let sandbox_flag = if cli.no_sandbox || cli.yolo {
        Some(hrdr_tools::SandboxMode::None)
    } else {
        cli_sandbox
    };

    // The working directory decides whether this session may be steered by files
    // in it. The DECISION is made here — before provider setup and before
    // anything reads `AGENTS.md` or a project command (`Agent::new` does both,
    // and the TUI builds one immediately) — so a refusal is one refusal message
    // on stderr, after any config warnings, and no model call happens. The jail
    // the decision implies is applied just before dispatch instead, after every
    // layer that can set `sandbox` or `read_only`; see there for why.
    let trust_flag = if cli.trust {
        TrustFlag::Once
    } else if cli.trust_always {
        TrustFlag::Always
    } else {
        TrustFlag::None
    };
    // Whether the user explicitly asked for the session sandbox to be `jail`:
    // the config file or environment (already in `config.sandbox`) or
    // `--sandbox jail` here, with `--no-sandbox`/`--yolo` turning it off. Kept
    // apart from a profile's declared sandbox (`--agent prisoner`), which is not
    // the user asking for the session mode, so an untrusted headless run still
    // refuses unless the session itself was put in jail on purpose.
    let explicit_jail = match sandbox_flag {
        Some(mode) => mode == hrdr_tools::SandboxMode::Jail,
        None => config.sandbox == hrdr_tools::SandboxMode::Jail,
    };
    // The question's wording follows the mode the session will really have,
    // `--agent` included; whether it is jailed is computed only when asked.
    let trust_mode = trust_gate_mode_for_cli(&cli, explicit_jail, &config, sandbox_flag);
    let trust_jail = match trust_gate(
        &config.cwd,
        trust_mode,
        trust_flag,
        &ui,
        config.unix_style_paths,
    ) {
        TrustGate::Proceed => false,
        TrustGate::Jail => true,
        TrustGate::Stop => return 0,
        TrustGate::Refuse(message) => {
            if run_json {
                emit_run_json_error(RunExitClass::Config, &message);
            }
            return run_exit::CONFIG;
        }
    };
    // Carry the answer on the config so `--agent` resolution here and
    // `resolve_agent_profiles` in `Agent::new` see it: an untrusted directory
    // contributes no project agent files. The full untrusted jail — including
    // the read-only posture — is applied after `--agent` below.
    if trust_jail {
        config.project_trusted = false;
    }
    // `hrdr mcp` checks trust per session working directory at tool-call time;
    // `hrdr acp` checks it per `session/new` cwd. Their own launch directory
    // only contributes `--trust`/`--trust-always` to the process trust set, so an
    // untrusted launch directory must not supply project agent files to the base
    // config.
    if matches!(cli.command, Some(Command::Mcp { .. } | Command::Acp))
        && !hrdr_agent::trust::is_trusted_for_session(&config.cwd)
    {
        config.project_trusted = false;
    }

    // ── The identity edge ───────────────────────────────────────────────────
    // config.toml, the environment and the CLI each name the model with ONE key —
    // `model = "provider://model"`, `$HRDR_MODEL`, `--model`. Each is a `ModelSpec`:
    // a `provider://model` names the whole identity, a bare id names a model on the
    // provider already in effect. They are layered here, lowest first, and what the
    // core sees is the one `ModelRef` they settle to.
    //
    // The provider "already in effect" at launch, when nothing above names one, is
    // the last-used identity (recorded by the `/model` picker and `/login`) — the
    // launch fallback, and the ONLY place startup consults that interactive store.
    // A delegation never does: it must resolve the same on every machine and in CI.
    let store = hrdr_agent::load_last_models();
    let cli_spec = match cli
        .model
        .as_deref()
        .map(str::parse::<hrdr_agent::ModelSpec>)
        .transpose()
    {
        Ok(spec) => spec,
        Err(error) => {
            let error = anyhow::anyhow!(
                "--model {}: {error}",
                cli.model.as_deref().unwrap_or_default()
            );
            return setup_failure(error, is_run, run_json);
        }
    };
    let named_specs = hrdr_agent::named_model_specs();
    let specs: Vec<hrdr_agent::ModelSpec> =
        named_specs.iter().chain(cli_spec.iter()).cloned().collect();
    // `$HRDR_MODEL` / config.toml settle the identity a NEW session starts on —
    // the default, not a pin — so auto-resume and `/resume` keep the session's
    // saved model. An explicit CLI `--model` still outranks startup auto-resume
    // (passed into `hrdr_tui::run` as `explicit_model`), while manual `/resume`
    // always adopts the selected session's model.
    let identity = match settle_identity(&store, &specs, &config) {
        Ok(identity) => identity,
        Err(error) => return setup_failure(error, is_run, run_json),
    };

    // The endpoint the identity's provider resolves to — its key, headers and
    // api-version with it. **The endpoint is a property of the provider**: it comes
    // from the built-in preset, or from the `[providers.<name>]` table that DEFINES
    // that provider, and from nowhere else. There is no flag, env var or free-floating
    // config key that can move a provider onto someone else's address — which is what
    // makes it impossible for a provider's API key to be sent to an endpoint that is
    // not its own. A server of your own is a provider you define.
    let name = identity.provider().as_str().to_string();
    let Some(p) = config.resolve_provider(&name) else {
        let error = anyhow::anyhow!(
            "unknown provider '{name}' (built-ins: {}; or define [providers.{name}] in config)",
            hrdr_agent::BUILTIN_PROVIDERS.join(", ")
        );
        return setup_failure(error, is_run, run_json);
    };
    config.base_url = p.base_url.clone();
    // Key precedence: inline > key_env var > credential saved by `/login`.
    // Unified readiness folds in trusted ChatGPT OAuth: a built-in ChatGPT login
    // with usable/refreshable credentials is `OAuth` (no key), so it must not draw
    // the missing-key warning. Only a genuinely unconfigured remote provider
    // (`Missing`) warns; the copy is unchanged. `_or_public` supplies Zen's
    // anonymous key when nothing else resolves, so a logged-out session can still
    // run its free models — `auth_state` stays `Anonymous` rather than `Key`, so
    // the picker knows to narrow to those.
    let auth_state = hrdr_agent::provider_auth_state(&name, &p, None, None);
    if let Some(key) = hrdr_agent::resolve_api_key_or_public(&name, &p, None, None) {
        config.api_key = Some(key);
    } else if config.api_key.is_none() && auth_state == hrdr_agent::ProviderAuthState::Missing {
        eprintln!("hrdr: {}", hrdr_app::missing_credential_hint(&name, &p));
    } else if auth_state == hrdr_agent::ProviderAuthState::PlanUseOff {
        eprintln!("hrdr: {}", hrdr_app::CHATGPT_PLAN_OFF_HINT);
    }
    // Surface when the key hrdr will use comes from the environment — a stray
    // `OPENAI_API_KEY` silently overriding a `/login` credential should be
    // visible, not mysterious.
    if let Some(var) = hrdr_agent::api_key_env_source(&p) {
        eprintln!(
            "hrdr: using the API key from ${var} (environment) for '{name}' — overrides any /login credential"
        );
    }
    // Stamp the provider's flat preset — EXCEPT for the Codex endpoint, whose preset
    // is only right for its default model (gpt-5.5 = 272k) and would over-state a
    // smaller entitled model (a 128k codex model). Codex is resolved per-model below,
    // once the final model is known.
    if config.context_window.is_none() && p.base_url != hrdr_agent::CHATGPT_CODEX_BASE_URL {
        config.context_window = p.context_window;
    }
    config.headers = p.headers.into_iter().collect();
    config.api_version = p.api_version;
    let remote_provider = p.remote;

    config.model = identity;
    let mut launch_overrides = hrdr_app::LaunchOverrides {
        ui: ui_overrides,
        ..Default::default()
    };
    if let Some(e) = cli.effort {
        config.effort = Some(e);
        launch_overrides.agent.effort = config.effort.clone();
    }
    if let Some(m) = cli.subagent_model {
        match m.parse() {
            Ok(spec) => config.subagent_model = Some(spec),
            Err(error) => {
                let error = anyhow::anyhow!("--subagent-model {m}: {error}");
                return setup_failure(error, is_run, run_json);
            }
        }
    }
    if let Some(d) = cli.memory_dir {
        config.memory_dir = Some(d);
    }
    // A mistyped sandbox mode is never dropped silently: quietly running
    // unconfined is the failure this flag exists to prevent. Parsed before the
    // trust gate so its warning precedes a refusal; the valid mode is applied
    // here, before `--agent`, and overrides a profile's declared mode inside
    // `config_for_agent_profile` (except built-in `prisoner`).
    if let Some(m) = cli_sandbox {
        config.sandbox = m;
    }
    // `--no-sandbox` and `--yolo` are the same switch under two names, both
    // exclusive with `--sandbox`, so order between them cannot matter.
    if cli.no_sandbox || cli.yolo {
        config.sandbox = hrdr_tools::SandboxMode::None;
    }
    // The session baseline and the explicit sandbox flag are settled here,
    // before `--agent`: `sandbox_flag` is runtime-only (never config or
    // `HRDR_SANDBOX`) and carries the flag to every delegated and restored
    // sub-agent as well as the main agent.
    config.session_sandbox = config.sandbox;
    config.sandbox_flag = sandbox_flag;
    // `--agent NAME`: run the main loop AS that agent — adopt its prompt, tool
    // scope, model/provider, and knobs. Resolved from the same set as the `task`
    // tool (built-ins + discovered files + config), applied onto the main config
    // (delegation + MCP are kept, unlike a delegated sub-agent).
    // An `--agent` profile that carries its own model pins the identity just as
    // `--model` does: a deliberate choice, never recovered from.
    let mut agent_pins_model = false;
    let mut launch_builtin_jail = false;
    if let Some(name) = cli.agent.as_deref() {
        let profile = match hrdr_agent::resolve_main_agent_profile(&config, name) {
            Ok(profile) => profile,
            Err(error) => return setup_failure(error, is_run, run_json),
        };
        agent_pins_model = profile.model.is_some();
        launch_builtin_jail = profile.keeps_builtin_jail();
        // The resolved name travels with the launch so the frontend can say what
        // the main agent is running as: `AgentConfig` carries the profile's
        // effects (prompt, tools, sandbox), never its name.
        launch_overrides.profile = Some(profile.name.clone());
        config = match hrdr_agent::config_for_agent_profile(&config, &profile) {
            Ok(config) => config,
            Err(error) => return setup_failure(error, is_run, run_json),
        };
    }
    launch_overrides.sandbox_flag = sandbox_flag;
    launch_overrides.declared_sandbox = config.declared_sandbox;
    launch_overrides.builtin_jail = launch_builtin_jail;
    launch_overrides.trust_flag = matches!(trust_flag, TrustFlag::Once | TrustFlag::Always);
    if let Some(b) = cli.auto_compact.as_deref() {
        match hrdr_agent::parse_toggle_or_num(b) {
            Some(b) => {
                config.auto_compact = b;
                launch_overrides.agent.auto_compact = Some(b);
            }
            // A mistyped `--auto-compact` is never dropped silently — the
            // failure mode is compaction left ON for a user who meant to
            // disable it. The `$HRDR_AUTO_COMPACT` env path warns through
            // `env_warning`; the flag mirrors the `--sandbox` arm above.
            None => eprintln!(
                "warning: --auto-compact: {:?} is not a boolean or a number (> 0 = on) — \
                 keeping {}",
                b, config.auto_compact
            ),
        }
    }
    if let Some(s) = cli.auto_compact_size.as_deref() {
        // Same rule as the config file and env: a value the agent cannot use is
        // reported and the current setting kept, never dropped silently.
        let current = config
            .auto_compact_size
            .map(hrdr_agent::AutoCompactSize::as_str)
            .unwrap_or_else(|| "unset".to_string());
        match hrdr_agent::AutoCompactSize::parse(s) {
            Ok(size) => {
                let floor = hrdr_agent::auto_compact_floor(config.preserve_recent_tokens);
                match size {
                    hrdr_agent::AutoCompactSize::Tokens(tokens) if tokens < floor => eprintln!(
                        "warning: --auto-compact-size: resolves to {tokens} tokens, below the \
                         {floor}-token minimum (preserve_recent_tokens = {}); must be at least \
                         {floor} — keeping {current}",
                        config.preserve_recent_tokens
                    ),
                    _ => {
                        config.auto_compact_size = Some(size);
                        launch_overrides.agent.auto_compact_size = Some(size);
                    }
                }
            }
            Err(reason) => {
                eprintln!("warning: --auto-compact-size: {reason} — keeping {current}");
            }
        }
    }
    if let Some(n) = cli.compaction_reserved {
        config.compaction_reserved = n;
        launch_overrides.agent.compaction_reserved = Some(n);
    }
    if let Some(n) = cli.max_readonly_subagents {
        config.max_readonly_subagents = Some(n);
    }
    if let Some(n) = cli.max_write_subagents {
        config.max_write_subagents = Some(n);
    }
    // Appended, never assigned: config's own list stays, and both sit on top of
    // the built-in package-manager caches (`package_cache_roots`). A flag that
    // replaced them would make "allow one extra path" silently mean "and take
    // away every dependency cache".
    config
        .sandbox_writable_roots
        .extend(cli.sandbox_writable_root);
    if let Some(p) = cli.prompt_cache {
        config.prompt_cache = Some(p);
    }
    if let Some(addr) = cli.peer_listen_addr {
        config.peer_listen_addr = Some(addr.to_string());
    }
    if cli.remote_control {
        config.hub.auto_connect = true;
    }
    cli.retention.apply(&mut config);

    if remote_provider && config.has_default_model() {
        eprintln!(
            "hrdr: set a model with --model (run `hrdr models` to list this provider's models)"
        );
    }

    // ── Is the settled identity real? ───────────────────────────────────────
    // The identity is final here — every layer has spoken, `--agent` included — so
    // this is the first and only moment it can be checked as a whole. Everything
    // below is network-free except the one `default` probe, and nothing below
    // consults the interactive last-used store: validation is store-free, so a
    // `hrdr run` in CI validates exactly what it will send.
    let listing = matches!(cli.command, Some(Command::Models));
    // Only a bare `hrdr` has someone at the keyboard to answer a picker; every
    // subcommand is headless and must choose deterministically (or keep the
    // fatal error).
    let interactive = cli.command.is_none();
    let mut refused_startup = None;
    if let Err(e) = box_future(|| startup_checks(&config, listing)).await {
        let deliberate = cli.model.is_some() || agent_pins_model;
        match plan_startup_failure(e, listing, interactive, deliberate) {
            // `hrdr models` keeps listing on the model it was asked about.
            StartupPlan::Warn(notice) => eprintln!("hrdr: {notice}"),
            // A person is at the keyboard: say why, then let them choose. Until
            // they pick, the session stays on the refused identity — hrdr never
            // substitutes a model silently.
            StartupPlan::Ask { refused, notice } => {
                refused_startup = Some(hrdr_tui::RefusedDefault { refused, notice });
            }
            // Nobody can answer: name the model and why, and run on it.
            StartupPlan::Headless { reference, notice } => {
                eprintln!("hrdr: {notice}");
                config.model = reference;
            }
            StartupPlan::Exit(error) => {
                if run_json {
                    emit_run_json_error(RunExitClass::Provider, &format!("{error:#}"));
                }
                eprintln!("hrdr: {error:#}");
                return if is_run {
                    run_exit::PROVIDER
                } else {
                    // Non-`run` refusals keep clap's usage code (2), as before.
                    run_exit::USAGE
                };
            }
        }
    }

    // Resolve the context window (drives the status bar's "X of Y" + the
    // auto-compaction threshold). Precedence: an explicit config/provider value
    // wins; else the models.dev catalog answers network-free (`Agent::new` picks
    // it up and publishes it before the first frame); else the endpoint's own
    // advertisement (vLLM's `max_model_len`, llama.cpp's `/props` n_ctx, …) is
    // learned in the background — the TUI probes it via `spawn_context_probe`,
    // and `hrdr run` awaits it inside `run_headless` before the turn.
    //
    // Nothing here waits on the network: a slow or firewall-DROPped endpoint must
    // not hold first paint open, and the probe that used to sit here cost every
    // launch a `GET /v1/models` (plus `/props`) round trip — up to the whole 3s
    // budget — for a window the catalog often already knows.
    if config.context_window.is_none() {
        // The Codex endpoint 401s on `/v1/models`, so a server probe can't read
        // it. Resolve per-model from the account catalog cache instead — now
        // that the final model is known — falling back to the preset floor.
        // Network-free.
        if config.base_url == hrdr_agent::CHATGPT_CODEX_BASE_URL {
            config.context_window = hrdr_agent::context_window_for(
                Some(config.model.provider().as_str()),
                &config.base_url,
                config.model.model(),
            );
        }
    }

    // Where the trust jail is applied — after every layer that can set
    // `sandbox` or `read_only` (`--sandbox`/`--no-sandbox`/`--yolo`, then
    // `--agent`) and before the command is dispatched, so `Agent::new` sees it.
    // Applying it at the decision above let those flags overwrite it and opened
    // an untrusted directory unjailed; keep it here.
    if trust_jail {
        config.apply_untrusted_jail();
        launch_overrides.sandbox_flag = None;
    }

    // One-time adoption of project folders keyed by an earlier cwd-slug scheme:
    // the first instance launched moves old `sessions/<old-slug>/` and
    // `memory/projects/<old-slug>/` folders into the new layout, under a disk
    // lock so two simultaneous starts cannot race it. Idempotent, so later
    // starts find nothing to do and stay quiet; a folder the sweep can never
    // attribute is reported once.
    let migration_notices = hrdr_agent::migrate_legacy_project_dirs(
        &hrdr_agent::SessionStore::default_root(),
        hrdr_agent::memory_projects_root(config.memory_dir.as_deref()).as_deref(),
    )
    .notice_lines();
    if cli.command.is_some() {
        for line in &migration_notices {
            eprintln!("hrdr: {line}");
        }
    }

    match cli.command {
        Some(Command::Run {
            json,
            quiet,
            max_steps,
            max_cost,
            allow_unpriced,
            prompt,
        }) => {
            if let Some(cost) = max_cost
                && !hrdr_agent::valid_max_cost(cost)
            {
                let error = anyhow::anyhow!("--max-cost must be a finite, non-negative number");
                if run_json {
                    emit_run_json_error(RunExitClass::Config, &error.to_string());
                }
                print_error(&error);
                return run_exit::CONFIG;
            }
            if let Some(n) = max_steps {
                config.max_steps = n;
            }
            if max_cost.is_some() {
                config.max_cost = max_cost;
            }
            // Accepted with or without `--max-cost` (a harmless no-op without a
            // cap); the flag only overrides config when actually passed.
            if allow_unpriced {
                config.allow_unpriced = true;
            }
            match box_future(|| run_headless(config, prompt.join(" "), json, quiet)).await {
                Ok(class) => class.code(),
                Err(failure) => {
                    print_error(&failure.error);
                    failure.class.code()
                }
            }
        }
        Some(Command::Models) => match box_future(|| list_models(config)).await {
            Ok(()) => 0,
            Err(error) => {
                print_error(&error);
                run_exit::OTHER
            }
        },
        Some(Command::Acp) => match box_future(|| acp_cli::run(config, explicit_jail)).await {
            Ok(()) => 0,
            Err(error) => {
                print_error(&error);
                run_exit::OTHER
            }
        },
        Some(Command::Mcp {
            max_cost,
            mcp_max_cost_total,
            mcp_max_sessions,
            mcp_linger_secs,
        }) => {
            if let Some(cost) = max_cost
                && !hrdr_agent::valid_max_cost(cost)
            {
                let error = anyhow::anyhow!("--max-cost must be a finite, non-negative number");
                print_error(&error);
                return run_exit::CONFIG;
            }
            if let Some(cap) = mcp_max_cost_total
                && !hrdr_agent::valid_max_cost(cap)
            {
                let error =
                    anyhow::anyhow!("--mcp-max-cost-total must be a finite, non-negative number");
                print_error(&error);
                return run_exit::CONFIG;
            }
            if mcp_max_sessions == Some(0) {
                let error = anyhow::anyhow!(
                    "--mcp-max-sessions must be at least 1 (0 would refuse every session)"
                );
                print_error(&error);
                return run_exit::CONFIG;
            }
            if let Some(secs) = mcp_linger_secs
                && secs > hrdr_agent::MAX_MCP_LINGER_SECS
            {
                let error = anyhow::anyhow!(
                    "--mcp-linger-secs must be at most {} seconds",
                    hrdr_agent::MAX_MCP_LINGER_SECS
                );
                print_error(&error);
                return run_exit::CONFIG;
            }
            if let Some(cap) = mcp_max_cost_total {
                config.mcp_max_cost_total = Some(cap);
            }
            if let Some(cap) = mcp_max_sessions {
                config.mcp_max_sessions = Some(cap);
            }
            if let Some(secs) = mcp_linger_secs {
                config.mcp_linger_secs = secs;
            }
            match box_future(|| {
                mcp_cli::run(mcp_cli::McpOptions {
                    config,
                    max_cost,
                    explicit_jail,
                    global_args: forwarded_config_args,
                })
            })
            .await
            {
                Ok(()) => 0,
                Err(error) => {
                    print_error(&error);
                    run_exit::OTHER
                }
            }
        }
        Some(Command::Session(args)) => match box_future(|| session_cli::run(config, args)).await {
            Ok(()) => 0,
            Err(error) => {
                print_error(&error);
                run_exit::OTHER
            }
        },
        Some(Command::Hub(_)) | Some(Command::Peer(_)) | Some(Command::AcpMcpProxy) => {
            unreachable!("handled before provider setup")
        }
        // Trailing words are a command for the TUI to run at startup — the same
        // line the input box would take. Joined, so `hrdr /model gpt-5` and
        // `hrdr "/model gpt-5"` mean the same thing.
        None => {
            let startup_words = cli.input;
            let command = (!startup_words.is_empty()).then(|| startup_words.join(" "));
            let explicit_model = cli.model.is_some();
            match box_future(|| {
                hrdr_tui::run(
                    config,
                    ui,
                    LOGO_ART,
                    hrdr_tui::StartupInput {
                        command,
                        rebirth_target,
                        notices: migration_notices,
                    },
                    refused_startup,
                    launch_overrides,
                    explicit_model,
                )
            })
            .await
            {
                Ok(hrdr_tui::RunOutcome::Exit) => 0,
                Ok(hrdr_tui::RunOutcome::Rebirth(rebirth)) => {
                    // A successful `exec` never returns on Unix; any message
                    // here means the relaunch failed after the session was
                    // saved, and is reported loudly rather than exiting 0.
                    // The exec ends this process without the wait in `main`.
                    box_future(hrdr_agent::wait_for_chatgpt_refreshes).await;
                    eprintln!(
                        "hrdr: {}",
                        relaunch::relaunch(&rebirth, launch_argv, &startup_words)
                    );
                    run_exit::OTHER
                }
                Err(error) => {
                    print_error(&error);
                    run_exit::OTHER
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guards only against unboxed subcommand futures re-inflating `run_main`'s
    /// generator state machine. It does not catch inline `Box::pin(...)` debug
    /// temporaries (removing `#[inline(never)]` on `box_future`) or synchronous
    /// `Cli::parse()` stack usage; Windows CI exercises the full 1 MiB startup
    /// path directly.
    #[test]
    fn run_main_future_stays_small_on_the_stack() {
        let future = run_main(Cli::parse_from(["hrdr", "models"]), None, &[]);
        let size = std::mem::size_of_val(&future);
        assert!(
            size <= 8 * 1024,
            "run_main future is {size} bytes; keep large subcommand futures boxed"
        );
    }

    #[test]
    fn rebirth_session_env_is_read_and_stripped() {
        use std::cell::RefCell;
        use std::ffi::OsString;

        assert_eq!(REBIRTH_SESSION_ENV, "HRDR_REBIRTH_SESSION");
        let removed = RefCell::new(None);
        let read = take_rebirth_session_with(
            |name| {
                assert_eq!(name, REBIRTH_SESSION_ENV);
                Some(OsString::from("  session-1 \n"))
            },
            |name| *removed.borrow_mut() = Some(name.to_string()),
        );
        assert_eq!(read.as_deref(), Some("session-1"));
        assert_eq!(
            removed.borrow().as_deref(),
            Some(REBIRTH_SESSION_ENV),
            "the variable is stripped after reading so children cannot inherit it"
        );
    }

    #[test]
    fn absent_rebirth_env_does_not_strip_or_invent_a_target() {
        let removed = std::cell::Cell::new(false);
        let read = take_rebirth_session_with(|_| None, |_| removed.set(true));
        assert_eq!(read, None);
        assert!(
            !removed.get(),
            "nothing to remove when the variable is absent"
        );
    }

    #[test]
    fn a_blank_rebirth_env_still_strips_and_never_falls_back_silently() {
        use std::cell::RefCell;
        use std::ffi::OsString;

        let removed = RefCell::new(None);
        let read = take_rebirth_session_with(
            |_| Some(OsString::from("   ")),
            |name| *removed.borrow_mut() = Some(name.to_string()),
        );
        assert_eq!(
            read.as_deref(),
            Some(""),
            "a present blank target is returned for the resume path to refuse"
        );
        assert_eq!(removed.borrow().as_deref(), Some(REBIRTH_SESSION_ENV));
    }
}
