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

/// Items (runs, or components) the probe creates.
const ITEMS: usize = 200;
const CHECKPOINTS: [usize; 5] = [0, 25, 50, 100, 200];
/// Tool rounds per run: about 20 KB of result each, about 0.7 MB in all.
const ROUNDS: usize = 35;
const FILE_LINES: usize = 200;

#[derive(Clone, Copy, PartialEq)]
enum Logs {
    /// Nobody drains the event logs: `hrdr mcp`, `acp`, `run`.
    Kept,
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
        "clients" | "guardrails" | "guardrails-used" | "agents" => components(&variant),
        "server-only" => server_only().await,
        "empty" => spawned(0, Logs::Compacted, hrdr_tools::SandboxMode::None).await,
        "history-kept" => spawned(ROUNDS, Logs::Kept, hrdr_tools::SandboxMode::None).await,
        "history-compacted" => {
            spawned(ROUNDS, Logs::Compacted, hrdr_tools::SandboxMode::None).await
        }
        "history-panes" => spawned(ROUNDS, Logs::Panes, hrdr_tools::SandboxMode::None).await,
        "history-sandboxed" => {
            spawned(ROUNDS, Logs::Compacted, hrdr_tools::SandboxMode::Write).await
        }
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

/// One suspect at a time, without any run.
fn components(variant: &str) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = probe_cfg(
        "http://127.0.0.1:1/v1".to_string(),
        dir.path(),
        hrdr_tools::SandboxMode::None,
    );
    let mut held: Vec<Box<dyn std::any::Any>> = Vec::with_capacity(ITEMS);
    for n in 0..=ITEMS {
        if CHECKPOINTS.contains(&n) {
            measure(&format!("{n} items"));
        }
        if n == ITEMS {
            break;
        }
        match variant {
            "clients" => held.push(Box::new(hrdr_llm::Client::new(
                cfg.base_url.clone(),
                None,
                "test-model",
            ))),
            "guardrails" => held.push(Box::new(hrdr_tools::default_guardrails())),
            "guardrails-used" => {
                let rails = hrdr_tools::default_guardrails();
                for rail in &rails {
                    std::hint::black_box(
                        rail.pattern
                            .is_match("git add src/lib.rs && git commit -m 'x' | cat"),
                    );
                }
                held.push(Box::new(rails));
            }
            "agents" => held.push(Box::new(Agent::new(cfg.clone()).unwrap())),
            other => panic!("unknown component {other}"),
        }
    }
    drop(held);
    measure("after dropping all");
    trim("after malloc_trim");
}

/// The noise floor: what the in-process mock server and an HTTP client leave
/// behind after the same number of requests of the same sizes, with no agent.
async fn server_only() {
    let responses = (0..ITEMS * (ROUNDS + 1))
        .map(|_| MockResp::Sse(vec![stop_chunk("s"), "[DONE]".to_string()]))
        .collect();
    let server = MockServer::start(responses).await;
    let client = reqwest::Client::new();
    let url = format!("{}/chat/completions", server.base_url());
    for n in 0..=ITEMS {
        if CHECKPOINTS.contains(&n) {
            measure(&format!("{n} runs"));
        }
        if n == ITEMS {
            break;
        }
        for round in 0..=ROUNDS {
            let body = vec![b'x'; 20_000 * round + 1_000];
            let reply = client.post(&url).body(body).send().await.unwrap();
            reply.bytes().await.unwrap();
        }
    }
    trim("after malloc_trim");
}

fn probe_cfg(
    base_url: String,
    cwd: &std::path::Path,
    sandbox: hrdr_tools::SandboxMode,
) -> AgentConfig {
    let mut cfg = test_cfg(base_url, cwd);
    cfg.sandbox = sandbox;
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
fn census(parent: &Agent, panes: &PaneSet) {
    let registry = parent.registry.clone();
    let agents: Vec<(u64, Option<crate::AgentHandle>)> =
        registry.with(|v| v.iter().map(|e| (e.key, e.agent.clone())).collect());
    let (mut held, mut messages, mut events, mut snapshots, mut snapshot_bytes) = (0, 0, 0, 0, 0);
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
            if let AgentEvent::History(history) = event {
                snapshots += 1;
                snapshot_bytes += message_bytes(&history);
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
         {snapshots} totalling {} KB; rows {rows} with {} KB; panes {} with {} entries; parent \
         messages {} KB",
        messages / 1024,
        snapshot_bytes / 1024,
        row_bytes / 1024,
        panes.subs().len(),
        panes
            .subs()
            .iter()
            .map(|p| p.transcript().len())
            .sum::<usize>(),
        message_bytes(parent.messages()) / 1024,
    );
}

/// What a frontend does while a run is going.
fn service(logs: Logs, registry: &crate::AgentRegistry, panes: &mut PaneSet) {
    match logs {
        Logs::Kept => {}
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
async fn spawned(rounds: usize, logs: Logs, sandbox: hrdr_tools::SandboxMode) {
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
    let mut cfg = probe_cfg(server.base_url(), work.path(), sandbox);
    cfg.subagents = true;
    cfg.child_transcript_dir = Some(Arc::new(std::sync::Mutex::new(Some(
        ChildTranscriptDir::new(session.path(), transcripts).unwrap(),
    ))));
    let mut parent = Agent::new(cfg).unwrap();
    let mut panes = PaneSet::new();

    for n in 0..=ITEMS {
        if CHECKPOINTS.contains(&n) {
            measure(&format!("{n} runs"));
            census(&parent, &panes);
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
        parent.drain_background(&mut |_| {}).await;
        // The worker frees its writer slot just after it publishes.
        tokio::time::sleep(Duration::from_millis(20)).await;
        service(logs, &parent.registry, &mut panes);
    }

    parent
        .tools
        .execute("agent_release", json!({ "all": true }), &parent.ctx)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    service(logs, &parent.registry, &mut panes);
    measure("after releasing all");
    census(&parent, &panes);
    trim("after malloc_trim");
    drop(panes);
    drop(parent);
    tokio::time::sleep(Duration::from_secs(1)).await;
    measure("after dropping parent");
    trim("after malloc_trim");
}
