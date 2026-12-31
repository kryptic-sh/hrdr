//! End-to-end through the real `SandboxedGhRunner`: a scripted `gh` program at
//! an explicit path (no `PATH` shim) drives arm → event → ack → re-arm, so the
//! shell-quoted spawn path (`sandboxed_shell_command`, unconfined in this
//! test's context) and the `gh api -i` output parsing run together instead of
//! through the in-process [`FakeGh`].

use super::armed::{
    COMMENT_AT,
    arm,
    armed_ctx,
    background_id,
    issue_poll_target,
    report_events,
    run,
    script_comment_tick,
    script_issue_baseline,
    script_quiet_tick,
    stop_watcher,
    wait_until,
    watch_runs,
};
use super::*;

use hrdr_tools::report_owed_to_model;

/// The scripted `gh` program: answers the endpoint (its last argument) from the
/// response files in `responses/` beside it, advancing one scripted response per
/// call. `<key>.<n>` holds the stdout to print; an optional `<key>.<n>.exit`
/// holds the exit status, since `gh` exits non-zero on a non-2xx response.
const SCRIPTED_GH: &str = r#"#!/bin/sh
dir=${0%/*}/responses
for arg in "$@"; do
  endpoint=$arg
done
key=$(printf '%s' "$endpoint" | tr -c 'A-Za-z0-9._-' '_')
printf '%s\n' "$endpoint" >> "$dir/invocations.log"
n=1
if [ -f "$dir/$key.count" ]; then
  n=$(cat "$dir/$key.count")
  n=$((n + 1))
fi
printf '%s' "$n" > "$dir/$key.count"
if [ ! -f "$dir/$key.$n" ]; then
  printf 'no scripted response for %s (call %s)\n' "$endpoint" "$n" >&2
  exit 1
fi
cat "$dir/$key.$n"
if [ -f "$dir/$key.$n.exit" ]; then
  exit "$(cat "$dir/$key.$n.exit")"
fi
exit 0
"#;

/// The response-file key the program derives from an endpoint: the same
/// `tr -c 'A-Za-z0-9._-' '_'` mapping it applies.
fn response_key(endpoint: &str) -> String {
    endpoint
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// A scripted `gh` program at an explicit path: a [`FakeGh`] used only as the
/// response plan, drained into the files the program serves in order.
struct ScriptedGh {
    program: PathBuf,
    responses: PathBuf,
}

impl ScriptedGh {
    fn new(root: &Path, plan: &FakeGh) -> Self {
        let dir = root.join("fake gh");
        let responses = dir.join("responses");
        std::fs::create_dir_all(&responses).expect("create the response dir");
        for (endpoint, outputs) in plan.scripted() {
            let key = response_key(&endpoint);
            for (index, output) in outputs.into_iter().enumerate() {
                let n = index + 1;
                std::fs::write(responses.join(format!("{key}.{n}")), &output.stdout)
                    .expect("write scripted stdout");
                if let Some(code) = output.exit_code.filter(|code| *code != 0) {
                    std::fs::write(responses.join(format!("{key}.{n}.exit")), code.to_string())
                        .expect("write scripted exit status");
                }
            }
        }
        let program = dir.join("gh");
        hrdr_test_support::write_script(&program, SCRIPTED_GH);
        Self { program, responses }
    }

    fn runner(&self) -> Arc<dyn GhRunner> {
        Arc::new(SandboxedGhRunner::with_program(
            self.program.to_string_lossy().into_owned(),
        ))
    }

    /// The endpoints the program was invoked with, one per line.
    fn invocations(&self) -> Vec<String> {
        std::fs::read_to_string(self.responses.join("invocations.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

fn registry_for(runner: &Arc<dyn GhRunner>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(NurtureArmTool::with_runner(Arc::clone(runner))));
    registry.register(Arc::new(NurturePollTool::with_runner(Arc::clone(runner))));
    registry.register(Arc::new(NurtureStatusTool));
    registry.register(Arc::new(NurtureAckTool));
    registry
}

#[test]
fn a_scripted_gh_program_drives_arm_event_ack_and_rearm() {
    with_root(|root| {
        run(async {
            let plan = FakeGh::new();
            script_issue_baseline(&plan);
            // The arm's own first poll reports a new comment from another login.
            script_comment_tick(&plan, None, "bob", "needs a reply");
            // Re-arming ticks quietly; the last few cover slack ticks.
            for _ in 0..6 {
                script_quiet_tick(&plan, Some(COMMENT_AT));
            }
            let gh = ScriptedGh::new(root, &plan);
            let registry = registry_for(&gh.runner());
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");

            assert_eq!(
                registry
                    .execute(
                        "nurture_poll",
                        json!({"watch_id": "e2e", "targets": issue_poll_target()}),
                        &ctx,
                    )
                    .await
                    .expect("baseline poll"),
                ""
            );

            let armed = arm(&registry, &ctx, "e2e", None).await;
            let watch_id = background_id(&armed);
            assert_eq!(armed["pending_count"], 1, "{armed}");
            let pending_ids: Vec<Value> = armed["pending_ids"]
                .as_array()
                .expect("pending ids")
                .clone();
            wait_until("the scripted event is reported as a watch run", || {
                !watch_runs(&ctx, watch_id).is_empty()
            })
            .await;
            let run = watch_runs(&ctx, watch_id)[0].clone();
            assert!(report_owed_to_model(&run), "the report wakes the model");
            let events = report_events(&run);
            assert!(
                events.iter().any(|e| e["kind"] == "issue.comment"
                    && e["id"]
                        .as_str()
                        .is_some_and(|id| id.contains("comment:100"))),
                "{events:?}"
            );

            let ack_out = registry
                .execute(
                    "nurture_ack",
                    json!({"watch_id": "e2e", "event_ids": pending_ids}),
                    &ctx,
                )
                .await
                .expect("ack");
            let ack: Value = serde_json::from_str(&ack_out).expect("ack output is JSON");
            assert_eq!(ack["acknowledged"], json!(pending_ids));
            assert_eq!(ack["pending_count"], 0);
            stop_watcher(&ctx, &state_dir, "e2e", watch_id).await;

            // Re-arm the same saved spec: arm's own first poll makes two
            // requests, and the re-armed watcher's first quiet tick two more.
            let before_rearm = gh.invocations().len();
            let rearmed = arm(&registry, &ctx, "e2e", None).await;
            assert_eq!(rearmed["pending_count"], 0, "{rearmed}");
            let rearmed_id = background_id(&rearmed);
            wait_until("the re-armed watch polls the scripted program", || {
                gh.invocations().len() >= before_rearm + 4
            })
            .await;
            assert!(
                watch_runs(&ctx, rearmed_id).is_empty(),
                "acked events are not replayed after re-arming"
            );
            let state = load_watch(&state_dir, "e2e").unwrap().unwrap();
            assert!(state.pending.is_empty());
            assert_eq!(state.last_error, None, "the 304 tick is not an error");
            stop_watcher(&ctx, &state_dir, "e2e", rearmed_id).await;
        });
    });
}
