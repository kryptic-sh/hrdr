//! TEMPORARY memory probe. Never lands on `main`: delete it together with
//! `.github/workflows/memory-probe.yml`.
//!
//! Each variant runs in a process of its own (`$HRDR_MEMORY_PROBE_VARIANT`), so
//! what the allocator keeps from one cannot show up in the next.

use std::time::{
    Duration,
    Instant,
};

use super::*;
use crate::{
    ChildTranscriptDir,
    LspMode,
    PaneSet,
};

/// Runs the probe creates.
const ITEMS: usize = 200;
const CHECKPOINTS: [usize; 5] = [0, 25, 50, 100, 200];
/// Tool rounds per run: about 20 KB of result each, about 0.7 MB in all.
const ROUNDS: usize = 35;
const FILE_LINES: usize = 200;

/// What becomes of a finished run's agent.
#[derive(Clone, Copy, PartialEq)]
enum Agents {
    /// Left to be unloaded.
    Unloaded,
    /// A handle to each is held, so every one stays loaded: the baseline.
    Held,
    /// Left to be unloaded, then all loaded again once and let go.
    Reloaded,
}

#[derive(Clone, Copy)]
enum Logs {
    /// Drained as a frontend would, but no pane.
    Compacted,
    /// The TUI's `PaneSet::sync`.
    Panes,
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "temporary memory probe, run by memory-probe.yml"]
async fn the_memory_probe_reports_where_memory_goes() {
    let variant = std::env::var("HRDR_MEMORY_PROBE_VARIANT")
        .expect("set HRDR_MEMORY_PROBE_VARIANT to a variant name");
    println!(
        "=== variant {variant} (MALLOC_ARENA_MAX={:?}) ===",
        std::env::var_os("MALLOC_ARENA_MAX")
    );
    match variant.as_str() {
        "empty" => spawned(0, Logs::Compacted, false, Agents::Unloaded).await,
        "history-compacted" => spawned(ROUNDS, Logs::Compacted, false, Agents::Unloaded).await,
        "history-panes" => spawned(ROUNDS, Logs::Panes, false, Agents::Unloaded).await,
        // What the TUI does: its panes, and a session host's event tap.
        "history-tapped" => spawned(ROUNDS, Logs::Panes, true, Agents::Unloaded).await,
        "history-held" => spawned(ROUNDS, Logs::Panes, true, Agents::Held).await,
        "history-reloaded" => spawned(ROUNDS, Logs::Panes, true, Agents::Reloaded).await,
        other => panic!("unknown variant {other}"),
    }
}

fn status_kib(status: &str, key: &str) -> u64 {
    status
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kib| kib.parse().ok())
        .unwrap_or(0)
}

fn measure(label: &str) {
    let status = std::fs::read_to_string("/proc/self/status").expect("/proc/self/status");
    // SAFETY: `mallinfo2` takes nothing and returns a struct by value.
    let info = unsafe { libc::mallinfo2() };
    let mib = |bytes: usize| bytes as f64 / (1024.0 * 1024.0);
    println!(
        "{label:<28} VmRSS {:8.1}  VmSwap {:8.1}  in-use {:8.1}  free-kept {:8.1}  \
         mmapped {:8.1}  (MiB)  threads {}",
        status_kib(&status, "VmRSS:") as f64 / 1024.0,
        status_kib(&status, "VmSwap:") as f64 / 1024.0,
        mib(info.uordblks + info.hblkhd),
        mib(info.fordblks),
        mib(info.hblkhd),
        status_kib(&status, "Threads:"),
    );
}

fn trim(label: &str) {
    // SAFETY: `malloc_trim` only returns free heap pages to the kernel.
    unsafe { libc::malloc_trim(0) };
    measure(label);
}

fn probe_cfg(base_url: String, cwd: &std::path::Path) -> AgentConfig {
    let mut cfg = test_cfg(base_url, cwd);
    // The owner runs with `--yolo`.
    cfg.sandbox = hrdr_tools::SandboxMode::None;
    cfg.lsp = LspMode::Off;
    // Keeps the parent from starting the background provider-catalog refresh.
    cfg.delegated = true;
    cfg.tool_max_bytes = 24_000;
    cfg.tool_max_lines = 1_000;
    cfg
}

/// The replies of `ITEMS` runs, one after another: `rounds` tool calls
/// (alternating `read` and `shell`), then a 4 KB report.
fn script(rounds: usize, files: &std::path::Path) -> Vec<MockResp> {
    let report = format!("REPORT {}", "finding. ".repeat(450));
    let mut out = Vec::with_capacity(ITEMS * (rounds + 1));
    for _ in 0..ITEMS {
        for round in 0..rounds {
            let path = files.join(format!("f{round}.txt"));
            let (name, args) = if round % 2 == 0 {
                ("read", json!({ "path": path }))
            } else {
                (
                    "shell",
                    json!({
                        "command": format!("cat '{}'", path.display()),
                        "description": "print a file",
                    }),
                )
            };
            out.push(MockResp::Sse(vec![
                tool_start_chunk("c", &format!("call_{round}"), name),
                tool_args_chunk("c", &args.to_string()),
                tool_calls_stop_chunk("c"),
                "[DONE]".to_string(),
            ]));
        }
        out.push(MockResp::Sse(vec![
            text_chunk("c", &report),
            stop_chunk("c"),
            "[DONE]".to_string(),
        ]));
    }
    out
}

fn message_bytes(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .map(|m| {
            m.content.as_ref().map_or(0, String::len)
                + m.reasoning_content.as_ref().map_or(0, String::len)
                + m.tool_calls
                    .iter()
                    .flatten()
                    .map(|c| c.function.arguments.len())
                    .sum::<usize>()
        })
        .sum()
}

/// What is still reachable, to set beside what the allocator says.
fn census(parent: &Agent, panes: &PaneSet, tap: Option<&crate::session_host::probe::Tapped>) {
    let registry = parent.registry.clone();
    let agents: Vec<(u64, Option<crate::AgentHandle>)> = registry.with(|v| {
        v.iter()
            .map(|e| (e.key, e.agent.loaded().cloned()))
            .collect()
    });
    let (mut held, mut messages, mut events, mut histories) = (0, 0, 0, 0);
    for (key, agent) in &agents {
        if let Some(guard) = agent.as_ref().and_then(|a| a.try_lock()) {
            held += 1;
            messages += message_bytes(guard.messages());
        }
        for event in registry
            .events_since(*key, 0)
            .map_or_else(Vec::new, |e| e.0)
        {
            events += 1;
            if matches!(event, AgentEvent::History { .. }) {
                histories += 1;
            }
        }
    }
    let (rows, row_bytes) = {
        let tasks = parent.ctx.background_tasks.lock().unwrap();
        let bytes: usize = tasks
            .iter()
            .map(|t| t.log.len() + t.result.as_ref().map_or(0, String::len))
            .sum();
        (tasks.len(), bytes)
    };
    println!(
        "    held agents {held}, their messages {} KB; logged events {events}, of them History \
         {histories}; rows {rows} with {} KB; panes {} with {} entries; parent messages {} KB",
        messages / 1024,
        row_bytes / 1024,
        panes.subs().len(),
        panes
            .subs()
            .iter()
            .map(|p| p.transcript().len())
            .sum::<usize>(),
        message_bytes(parent.messages()) / 1024,
    );
    if let Some(tap) = tap {
        let retained = tap.retained();
        println!(
            "    host log holds {} events, of them History {}",
            retained.events, retained.histories,
        );
    }
}

/// What a frontend does while a run is going.
fn service(logs: Logs, registry: &crate::AgentRegistry, panes: &mut PaneSet) {
    match logs {
        Logs::Compacted => {
            let keys: Vec<u64> = registry.with(|v| v.iter().map(|e| e.key).collect());
            for key in keys {
                registry.compact(key, usize::MAX);
            }
        }
        Logs::Panes => panes.sync(registry),
    }
}

/// `ITEMS` sub-agents through the real `agent` tool, each finished and
/// delivered before the next starts, then all released.
async fn spawned(rounds: usize, logs: Logs, tapped: bool, keep: Agents) {
    let session = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    for round in 0..rounds {
        let body: String = (0..FILE_LINES)
            .map(|line| format!("{round:03}:{line:04} {}\n", "abcdefghi ".repeat(9)))
            .collect();
        std::fs::write(work.path().join(format!("f{round}.txt")), body).unwrap();
    }
    let server = MockServer::start(script(rounds, work.path())).await;
    let transcripts = session.path().join("subagents");
    std::fs::create_dir_all(&transcripts).unwrap();
    let mut cfg = probe_cfg(server.base_url(), work.path());
    cfg.subagents = true;
    cfg.child_transcript_dir = Some(Arc::new(std::sync::Mutex::new(Some(
        ChildTranscriptDir::new(session.path(), transcripts).unwrap(),
    ))));
    let mut parent = Agent::new(cfg).unwrap();
    let mut panes = PaneSet::new();
    let tap = tapped.then(|| crate::session_host::probe::tap(&parent.registry));

    let mut held = Vec::new();
    for n in 0..=ITEMS {
        if CHECKPOINTS.contains(&n) {
            // Lets the last unloads and the trim after them happen.
            tokio::time::sleep(Duration::from_secs(2)).await;
            measure(&format!("{n} runs"));
            census(&parent, &panes, tap.as_ref());
        }
        if n == ITEMS {
            break;
        }
        let mut ctx = parent.ctx.clone();
        ctx.call_id = Some(format!("spawn-{n}"));
        let args = json!({ "prompt": "Explore the files.", "description": "probe run" });
        parent.tools.execute("agent", args, &ctx).await.unwrap();
        let id = ctx
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .map(|t| t.id)
            .max()
            .expect("the spawn added a row");
        let started = Instant::now();
        let result = loop {
            service(logs, &parent.registry, &mut panes);
            let result = ctx
                .background_tasks
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.id == id && t.done)
                .and_then(|t| t.result.clone());
            if let Some(result) = result {
                break result;
            }
            assert!(started.elapsed() < Duration::from_secs(120), "run {n} hung");
            tokio::time::sleep(Duration::from_millis(16)).await;
        };
        assert!(result.contains("REPORT"), "run {n} went wrong: {result}");
        if keep == Agents::Held {
            let key = parent
                .registry
                .key_for_bg(id)
                .expect("the run is registered");
            held.push(parent.registry.loaded_handle(key).expect("still loaded"));
        }
        parent.drain_background(&mut |_| {}).await;
        // The worker frees its writer slot just after it publishes.
        tokio::time::sleep(Duration::from_millis(20)).await;
        service(logs, &parent.registry, &mut panes);
    }

    if keep == Agents::Reloaded {
        let keys: Vec<u64> = parent.registry.with(|v| {
            v.iter()
                .filter(|e| e.bg_id.is_some())
                .map(|e| e.key)
                .collect()
        });
        let started = Instant::now();
        let loaded: Vec<crate::AgentHandle> = keys
            .iter()
            .map(|key| parent.registry.load(*key).expect("the run loads"))
            .collect();
        println!(
            "    loaded {} runs in {:?}",
            loaded.len(),
            started.elapsed()
        );
        measure("all loaded again");
        drop(loaded);
        // The unloader backs off to 30 s between attempts.
        tokio::time::sleep(Duration::from_secs(35)).await;
        measure("unloaded again");
        census(&parent, &panes, tap.as_ref());
    }
    drop(held);

    parent
        .tools
        .execute("agent_release", json!({ "all": true }), &parent.ctx)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    service(logs, &parent.registry, &mut panes);
    measure("after releasing all");
    census(&parent, &panes, tap.as_ref());
    trim("after malloc_trim");
    if let Some(tap) = tap {
        // The registry's tap closure holds the log too.
        parent.registry.set_event_tap(None);
        drop(tap);
        measure("after dropping host log");
        trim("after malloc_trim");
    }
    drop(panes);
    drop(parent);
    tokio::time::sleep(Duration::from_secs(1)).await;
    measure("after dropping parent");
    trim("after malloc_trim");
}
