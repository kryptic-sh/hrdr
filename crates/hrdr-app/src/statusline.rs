//! The status-line payload: one flat JSON document describing the session,
//! written to a custom `statusline_command`'s stdin (and fed to hudr's native
//! renderer in-process). Additive changes only, keyed implicitly by `product`.
//! The flat keys are the canonical document. hudr 0.4.0's ingester reads
//! `cost.total_usd`, `vim.mode` and `subagents` instead, so the payload also
//! carries those three compatibility shapes — emitted only when the figure is
//! known, so a missing one stays "unknown" rather than reading as zero or free.
//! See plan 05 and the backlog.

use serde::{Serialize, Serializer};

use crate::StatusInputs;

/// Everything a status-line renderer shows that [`StatusInputs`] does not carry:
/// usage cost, cache accounting, sub-agent/task counts, and the chrome state the
/// bar itself derives elsewhere.
#[derive(Debug, Clone, Default)]
pub struct UsageExtras {
    /// The session's working directory as an **absolute** path — not the
    /// `~`-collapsed display form the bar shows. A renderer resolves the Git
    /// branch and repository from it, which a collapsed path cannot answer.
    pub cwd: String,
    /// Session name (the file stem), when the session has one.
    pub session: Option<String>,
    /// Session cost estimate in USD — a floor when `cost_partial`.
    pub cost_usd: f64,
    /// Whether unpriced calls were left out of `cost_usd`.
    pub cost_partial: bool,
    pub cache_read_tokens: usize,
    pub cache_write_tokens: usize,
    pub subagents_running: usize,
    pub subagents_total: usize,
    pub task_count: usize,
    /// Input pane mode (`normal` / `insert` / `select` / `s-line` / `s-block`),
    /// when the input pane has vim modes at all.
    pub vim_mode: Option<String>,
    /// What the agent is doing (`working` / `idle` / …), when known.
    pub agent_state: Option<String>,
    /// Terminal width in cells, when the frontend knows it.
    pub terminal_width: Option<u16>,
}

/// The shape hudr 0.4.0's ingester reads for cost. Emitted only when the session
/// has priced at least one call: a zero is "nothing known yet", not "free".
#[derive(Debug, Clone, Serialize)]
pub struct CostShape {
    pub total_usd: f64,
}

/// The shape hudr 0.4.0's ingester reads for the input pane's mode.
#[derive(Debug, Clone, Serialize)]
pub struct VimShape {
    pub mode: String,
}

/// One entry of the shape hudr 0.4.0's ingester reads for sub-agents. It matches
/// `status` against `"running"` case-insensitively; the counts are all this
/// document knows, so the shim exists to make hudr's totals match.
#[derive(Debug, Clone, Serialize)]
pub struct SubagentShape {
    pub status: &'static str,
}

/// The JSON document a status-line renderer consumes. Flat on purpose: hudr's
/// adapter reads one level, and an unset field is `null` rather than absent —
/// except the compatibility shapes below, which are omitted when unknown.
#[derive(Debug, Clone, Serialize)]
pub struct StatusLinePayload<'a> {
    pub product: &'static str,
    pub dir: &'a str,
    pub branch: Option<&'a str>,
    pub session: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub model: &'a str,
    pub effort: Option<&'a str>,
    pub sandbox: Option<&'a str>,
    pub vim_mode: Option<&'a str>,
    pub tokens_in: usize,
    pub tokens_out: usize,
    pub ctx_used: usize,
    pub context_window: Option<u32>,
    pub auto_compact_enabled: bool,
    pub compaction_reserved: u32,
    pub auto_compact_at: Option<u32>,
    #[serde(serialize_with = "finite_f64")]
    pub cost_usd: f64,
    pub cost_partial: bool,
    pub cache_read_tokens: usize,
    pub cache_write_tokens: usize,
    pub subagents_running: usize,
    /// Detached background commands still running — the native bar's `bg N`
    /// count, so a custom renderer can reproduce it.
    pub background_running: usize,
    pub subagents_total: usize,
    pub task_count: usize,
    #[serde(serialize_with = "finite_opt_f64")]
    pub ttft: Option<f64>,
    pub terminal_width: Option<u16>,
    pub agent_state: Option<&'a str>,
    /// hudr-compatibility shape: `{"total_usd": cost_usd}`, omitted when no call
    /// has been priced. The flat `cost_usd` stays canonical.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<CostShape>,
    /// hudr-compatibility shape: `{"mode": vim_mode}`, omitted when the input
    /// pane has no vim modes. The flat `vim_mode` stays canonical.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vim: Option<VimShape>,
    /// hudr-compatibility shape: one `{"status": "running" | "idle"}` per
    /// sub-agent, omitted when there are none. The flat `subagents_*` counts
    /// stay canonical.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagents: Option<Vec<SubagentShape>>,
}

/// Build the payload from the bar's inputs plus the figures the bar does not
/// show.
///
/// `dir` and `session` come from `extras`, never from `i`: [`StatusInputs`]
/// carries the bar's *display* forms (`dir` is `~`-collapsed), and a renderer
/// resolves Git from the payload's `dir`, so it needs the absolute path.
pub fn payload<'a>(i: &'a StatusInputs<'_>, extras: &'a UsageExtras) -> StatusLinePayload<'a> {
    StatusLinePayload {
        product: "hrdr",
        dir: &extras.cwd,
        branch: i.branch,
        session: extras.session.as_deref(),
        provider: i.provider,
        model: i.model,
        effort: i.effort,
        sandbox: i.sandbox,
        vim_mode: extras.vim_mode.as_deref(),
        tokens_in: i.tokens_in,
        tokens_out: i.tokens_out,
        ctx_used: i.ctx_used,
        context_window: i.context_window,
        auto_compact_enabled: i.auto_compact_enabled,
        compaction_reserved: i.compaction_reserved,
        auto_compact_at: i.auto_compact_at,
        cost_usd: extras.cost_usd,
        cost_partial: extras.cost_partial,
        cache_read_tokens: extras.cache_read_tokens,
        cache_write_tokens: extras.cache_write_tokens,
        subagents_running: extras.subagents_running,
        background_running: i.background_running,
        subagents_total: extras.subagents_total,
        task_count: extras.task_count,
        ttft: i.ttft,
        terminal_width: extras.terminal_width,
        agent_state: extras.agent_state.as_deref(),
        cost: cost_shape(extras),
        vim: extras
            .vim_mode
            .as_ref()
            .map(|mode| VimShape { mode: mode.clone() }),
        subagents: subagent_shapes(extras),
    }
}

/// The hudr-compatibility cost object, when the session has priced a call.
/// `cost_usd` is a floor once `cost_partial` is set, so a zero says "nothing
/// priced yet" rather than "free" and is left out. A non-finite figure is left
/// out too: serde_json refuses one, and it would take the whole document down.
fn cost_shape(extras: &UsageExtras) -> Option<CostShape> {
    (extras.cost_usd.is_finite() && extras.cost_usd > 0.0).then_some(CostShape {
        total_usd: extras.cost_usd,
    })
}

/// The hudr-compatibility sub-agent list, when there are any. This document
/// carries only counts, so the running ones come first and the rest are idle.
fn subagent_shapes(extras: &UsageExtras) -> Option<Vec<SubagentShape>> {
    if extras.subagents_total == 0 {
        return None;
    }
    let idle = extras
        .subagents_total
        .saturating_sub(extras.subagents_running);
    let running = (0..extras.subagents_running).map(|_| SubagentShape { status: "running" });
    let idle = (0..idle).map(|_| SubagentShape { status: "idle" });
    Some(running.chain(idle).collect())
}

/// Serialise `p` as one line of JSON, with no trailing newline.
pub fn to_json(p: &StatusLinePayload) -> String {
    // Nothing here can fail: every field is a scalar, and the floats pass through
    // the `finite_*` adapters that keep serde_json from refusing them.
    serde_json::to_string(p).expect("a flat scalar payload always serialises")
}

/// Write a non-finite float as `null`. `serde_json` refuses NaN/∞, and one such
/// figure would otherwise take the whole document down with it.
fn finite_f64<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if value.is_finite() {
        serializer.serialize_f64(*value)
    } else {
        serializer.serialize_none()
    }
}

/// [`finite_f64`] for an optional figure: unset and non-finite both write `null`.
fn finite_opt_f64<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
    match value.filter(|v| v.is_finite()) {
        Some(v) => serializer.serialize_f64(v),
        None => serializer.serialize_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs<'a>() -> StatusInputs<'a> {
        StatusInputs {
            dir: "/home/me/proj",
            branch: Some("main"),
            tokens_in: 1200,
            tokens_out: 90,
            ctx_used: 900,
            context_window: Some(200_000),
            auto_compact_enabled: true,
            compaction_reserved: 33_000,
            auto_compact_at: Some(167_000),
            provider: Some("anthropic"),
            model: "claude-sonnet-4-6",
            session: Some("hrdr"),
            sandbox: Some("Write"),
            background_running: 0,
            effort: Some("high"),
            ttft: Some(1.5),
            nerd_icons: false,
        }
    }

    fn extras() -> UsageExtras {
        UsageExtras {
            cwd: "/home/me/proj".to_string(),
            session: Some("hrdr".to_string()),
            cost_usd: 0.42,
            cost_partial: false,
            cache_read_tokens: 800,
            cache_write_tokens: 120,
            subagents_running: 1,
            subagents_total: 2,
            task_count: 3,
            vim_mode: Some("normal".to_string()),
            agent_state: Some("working".to_string()),
            terminal_width: Some(120),
        }
    }

    fn json(i: &StatusInputs, extras: &UsageExtras) -> serde_json::Value {
        serde_json::from_str(&to_json(&payload(i, extras))).expect("valid JSON")
    }

    /// Every field of the document, with the value it was built from.
    #[test]
    fn the_payload_carries_every_key_with_its_value() {
        let v = json(&inputs(), &extras());

        assert_eq!(v["product"], "hrdr");
        assert_eq!(v["dir"], "/home/me/proj");
        assert_eq!(v["branch"], "main");
        assert_eq!(v["session"], "hrdr");
        assert_eq!(v["provider"], "anthropic");
        assert_eq!(v["model"], "claude-sonnet-4-6");
        assert_eq!(v["effort"], "high");
        assert_eq!(v["sandbox"], "Write");
        assert_eq!(v["vim_mode"], "normal");
        assert_eq!(v["tokens_in"], 1200);
        assert_eq!(v["tokens_out"], 90);
        assert_eq!(v["ctx_used"], 900);
        assert_eq!(v["context_window"], 200_000);
        assert_eq!(v["auto_compact_enabled"], true);
        assert_eq!(v["compaction_reserved"], 33_000);
        assert_eq!(v["auto_compact_at"], 167_000);
        assert_eq!(v["cost_usd"], 0.42);
        assert_eq!(v["cost_partial"], false);
        assert_eq!(v["cache_read_tokens"], 800);
        assert_eq!(v["cache_write_tokens"], 120);
        assert_eq!(v["subagents_running"], 1);
        assert_eq!(v["background_running"], 0);
        assert_eq!(v["subagents_total"], 2);
        assert_eq!(v["task_count"], 3);
        assert_eq!(v["ttft"], 1.5);
        assert_eq!(v["terminal_width"], 120);
        assert_eq!(v["agent_state"], "working");

        // The key set, spelled out: a field dropped from the struct fails here
        // even though every remaining assertion still passes.
        let keys: std::collections::BTreeSet<&str> = v
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        let expected: std::collections::BTreeSet<&str> = [
            "product",
            "dir",
            "branch",
            "session",
            "provider",
            "model",
            "effort",
            "sandbox",
            "vim_mode",
            "tokens_in",
            "tokens_out",
            "ctx_used",
            "context_window",
            "auto_compact_enabled",
            "compaction_reserved",
            "auto_compact_at",
            "cost_usd",
            "cost_partial",
            "cache_read_tokens",
            "cache_write_tokens",
            "subagents_running",
            "background_running",
            "subagents_total",
            "task_count",
            "ttft",
            "terminal_width",
            "agent_state",
            "cost",
            "vim",
            "subagents",
        ]
        .into_iter()
        .collect();
        assert_eq!(keys, expected);
    }

    /// hudr 0.4.0's ingester reads `cost.total_usd`, `vim.mode` and
    /// `subagents[*].status` rather than the flat keys, so the payload carries
    /// both and they agree.
    #[test]
    fn hudr_compatibility_shapes_carry_the_known_figures() {
        let v = json(&inputs(), &extras());

        assert_eq!(v["cost"]["total_usd"].as_f64(), Some(0.42));
        assert_eq!(v["vim"]["mode"], "normal");
        let subagents = v["subagents"].as_array().expect("a subagent list");
        assert_eq!(subagents.len(), 2);
        assert_eq!(subagents[0]["status"], "running");
        assert_eq!(subagents[1]["status"], "idle");

        // The flat keys stay the canonical document.
        assert_eq!(v["cost_usd"], 0.42);
        assert_eq!(v["vim_mode"], "normal");
        assert_eq!(v["subagents_running"], 1);
        assert_eq!(v["subagents_total"], 2);
    }

    /// Nothing known means nothing emitted: a missing key reads as unknown,
    /// while a zero cost would read as free and an empty list as "no agents".
    #[test]
    fn hudr_compatibility_shapes_are_absent_when_unknown() {
        let v = json(&inputs(), &UsageExtras::default());

        for key in ["cost", "vim", "subagents"] {
            assert!(v.get(key).is_none(), "{key} is absent");
        }
        // The flat keys remain, with their own unknown values.
        assert_eq!(v["cost_usd"], 0.0);
        assert_eq!(v["vim_mode"], serde_json::Value::Null);
        assert_eq!(v["subagents_total"], 0);
        assert_eq!(v["subagents_running"], 0);
    }

    /// A zero cost is not "free": unpriced calls leave it at zero with
    /// `cost_partial` set, so there is no figure for hudr to show.
    #[test]
    fn zero_cost_does_not_emit_the_compatibility_shape() {
        let e = UsageExtras {
            cost_usd: 0.0,
            cost_partial: true,
            ..extras()
        };
        let v = json(&inputs(), &e);

        assert!(v.get("cost").is_none(), "cost is absent");
        assert_eq!(v["cost_usd"], 0.0);
        assert_eq!(v["cost_partial"], true);
    }

    /// `dir` and `session` come from the extras, not from the bar's inputs: the
    /// bar's `dir` is `~`-collapsed for display, and hudr resolves Git from the
    /// payload's `dir`, which a collapsed path cannot answer.
    #[test]
    fn the_payload_dir_and_session_come_from_the_extras() {
        let i = StatusInputs {
            dir: "~/Projects/x",
            session: Some("display-name"),
            ..inputs()
        };
        let e = UsageExtras {
            cwd: "/home/me/Projects/x".to_string(),
            session: Some("real-session".to_string()),
            ..extras()
        };
        let v = json(&i, &e);
        assert_eq!(v["dir"], "/home/me/Projects/x");
        assert_eq!(v["session"], "real-session");
        assert_ne!(v["dir"], i.dir);
        assert_ne!(v["session"], "display-name");
    }

    /// An unset field is `null`, not omitted — the adapter reads a key that is
    /// always there and treats its null as unknown.
    #[test]
    fn unset_fields_serialise_as_null() {
        let i = StatusInputs {
            branch: None,
            session: None,
            provider: None,
            effort: None,
            sandbox: None,
            context_window: None,
            auto_compact_at: None,
            ttft: None,
            ..inputs()
        };
        let v = json(&i, &UsageExtras::default());
        for key in [
            "branch",
            "session",
            "provider",
            "effort",
            "sandbox",
            "vim_mode",
            "context_window",
            "auto_compact_at",
            "ttft",
            "terminal_width",
            "agent_state",
        ] {
            assert!(v.get(key).is_some(), "{key} is present");
            assert!(v[key].is_null(), "{key} is null");
        }
        // Defaults are still real values, not unknown ones.
        assert_eq!(v["cost_usd"], 0.0);
        assert_eq!(v["tokens_in"], 1200);
    }

    /// Counts and figures stay JSON numbers — a renderer reads them, so a
    /// stringified count would be a silent break.
    #[test]
    fn numbers_stay_numbers_and_the_document_is_one_line() {
        let v = json(&inputs(), &extras());
        for key in [
            "tokens_in",
            "tokens_out",
            "ctx_used",
            "context_window",
            "compaction_reserved",
            "auto_compact_at",
            "cache_read_tokens",
            "cache_write_tokens",
            "subagents_running",
            "background_running",
            "subagents_total",
            "task_count",
            "terminal_width",
        ] {
            assert!(v[key].is_number(), "{key} is a number");
        }
        assert_eq!(v["tokens_in"].as_u64(), Some(1200));
        assert_eq!(v["cost_usd"].as_f64(), Some(0.42));
        assert_eq!(v["ttft"].as_f64(), Some(1.5));

        let line = to_json(&payload(&inputs(), &extras()));
        assert!(!line.contains('\n'), "one line: {line}");
        assert!(!line.ends_with('\n'), "no trailing newline: {line}");
    }

    /// A NaN/infinite figure must not take the document with it: serde_json
    /// refuses those, so they go out as `null` and everything else survives.
    #[test]
    fn non_finite_floats_serialise_as_null() {
        let e = UsageExtras {
            cost_usd: f64::NAN,
            ..extras()
        };
        let i = StatusInputs {
            ttft: Some(f64::INFINITY),
            ..inputs()
        };
        let v = json(&i, &e);
        assert!(v["cost_usd"].is_null());
        assert!(v["ttft"].is_null());
        assert_eq!(v["tokens_in"], 1200);

        // An infinite cost has no figure to show, so the compatibility object
        // is left out rather than serialising a number serde_json would refuse.
        let e = UsageExtras {
            cost_usd: f64::INFINITY,
            ..extras()
        };
        let v = json(&inputs(), &e);
        assert!(v["cost_usd"].is_null());
        assert!(v.get("cost").is_none(), "cost is absent");
    }
}
