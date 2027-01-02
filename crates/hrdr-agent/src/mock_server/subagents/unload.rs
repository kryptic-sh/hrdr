//! A finished run's agent leaving memory, and coming back from its state file.

use super::snapshots::{
    Kind,
    SettledRun,
    add_rich_turn,
};
use super::*;

use crate::AgentState;
use crate::delegation::{
    JailDirs,
    PANIC_FOR_TEST,
    TaskCancelTool,
    Unload,
};

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

fn unloaded(live: &crate::AgentRegistry, key: u64) -> bool {
    live.with(|v| {
        v.iter()
            .any(|e| e.key == key && matches!(e.agent, AgentState::Unloaded))
    })
}

fn report(text: &str) -> MockResp {
    MockResp::Sse(vec![
        text_chunk("c9", text),
        stop_chunk("c9"),
        "[DONE]".to_string(),
    ])
}

fn send(run_live: &crate::AgentRegistry, key: u64, text: &str) {
    assert!(matches!(
        run_live.send_prompt(key, crate::Envelope::user(crate::Steer::plain(text))),
        Some(crate::PromptDelivery::Delivered)
    ));
}

/// Spawn a run, let go of the test's handle and wait until it has left memory.
/// The unloader is then held off, so what a test loads next stays until the
/// test unloads it.
async fn unloaded_run(kind: Kind, later: Vec<MockResp>) -> SettledRun {
    let run = SettledRun::spawn(kind, later).await;
    let (live, key) = (run.live.clone(), run.key);
    let spare = crate::AgentHandle::new(crate::Agent::new(AgentConfig::default()).unwrap());
    let mut run = run;
    drop(std::mem::replace(&mut run.agent, spare));
    wait_for("the unload", || unloaded(&live, key)).await;
    live.hold_unloading(key).await;
    run
}

/// Nothing keeps a finished run's agent alive, and the next prompt gets it back
/// with its history, after which it leaves again.
#[tokio::test]
async fn a_finished_run_leaves_memory_and_is_loaded_by_the_next_prompt() {
    let run = SettledRun::spawn(Kind::Plain, vec![report("the second report")]).await;
    let SettledRun {
        agent,
        live,
        key,
        ctx,
        requests,
        ..
    } = run;
    let weak = agent.downgrade();
    drop(agent);

    wait_for("the unload", || unloaded(&live, key)).await;
    assert!(weak.upgrade().is_none(), "the agent is dropped");

    send(&live, key, "and then?");
    wait_for("the second request", || requests.lock().unwrap().len() == 3).await;
    assert!(
        requests.lock().unwrap()[2].1.contains("sub work done"),
        "the run came back with its history"
    );
    wait_for("the second unload", || unloaded(&live, key)).await;
    drop(ctx);
}

/// A prompt that lands between the save and the drop keeps the agent: nothing
/// is queued for an agent that is about to go.
#[tokio::test]
async fn a_prompt_that_arrives_during_the_save_keeps_the_agent() {
    let run = unloaded_run(Kind::Plain, vec![report("the second report")]).await;
    let (live, key) = (run.live.clone(), run.key);
    drop(live.load(key).expect("the run loads"));

    let outcome = live.try_unload_with(key, || send(&live, key, "one more"));

    assert_eq!(
        outcome,
        Unload::Kept("a message is waiting for it".to_string())
    );
    assert!(live.loaded_handle(key).is_some());
    wait_for("its turn", || run.requests.lock().unwrap().len() == 3).await;
}

/// Two callers that ask for an unloaded agent at once get the same one.
#[tokio::test]
async fn two_loads_at_once_load_the_agent_once() {
    let run = unloaded_run(Kind::Plain, Vec::new()).await;
    let (live, key) = (run.live.clone(), run.key);
    let load = |live: crate::AgentRegistry| tokio::task::spawn_blocking(move || live.load(key));

    let (first, second) = tokio::join!(load(live.clone()), load(live.clone()));

    let first = first.unwrap().expect("the run loads");
    assert!(first.is_same_agent(&second.unwrap().expect("the run loads")));
}

/// A run whose state cannot be saved stays in memory until it can.
#[tokio::test]
async fn a_run_that_cannot_be_saved_stays_loaded() {
    let run = unloaded_run(Kind::Plain, Vec::new()).await;
    let (live, key) = (run.live.clone(), run.key);
    drop(live.load(key).expect("the run loads"));
    let path = run.saved_path();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();

    let outcome = live.try_unload(key);

    assert!(
        matches!(&outcome, Unload::Kept(why) if why.contains("could not be saved")),
        "{outcome:?}"
    );
    assert!(live.loaded_handle(key).is_some());
    std::fs::remove_dir(&path).unwrap();
    assert_eq!(live.try_unload(key), Unload::Done);
}

/// A run with a command of its own still running stays until it has ended.
#[tokio::test]
async fn a_run_with_a_running_command_stays_loaded() {
    let run = unloaded_run(Kind::Plain, Vec::new()).await;
    let (live, key) = (run.live.clone(), run.key);
    let agent = live.load(key).expect("the run loads");
    let tasks = agent.lock().await.background_tasks();
    tasks.lock().unwrap().push(hrdr_tools::BackgroundTask {
        id: 900,
        kind: hrdr_tools::BackgroundKind::Command,
        ..Default::default()
    });
    drop(agent);

    let outcome = live.try_unload(key);

    assert!(
        matches!(&outcome, Unload::Kept(why) if why.contains("background commands")),
        "{outcome:?}"
    );
    tasks.lock().unwrap().clear();
    assert_eq!(live.try_unload(key), Unload::Done);
}

/// A load that fails says why, keeps the entry and its file, and the next one
/// tries again. An attachment whose stored bytes are gone is such a failure.
#[tokio::test]
async fn a_failed_load_keeps_the_entry_and_can_be_tried_again() {
    let run = unloaded_run(Kind::Plain, Vec::new()).await;
    let (live, key) = (run.live.clone(), run.key);
    let path = run.saved_path();
    let aside = path.with_extension("aside");
    std::fs::rename(&path, &aside).unwrap();

    let refused = live.load(key).err().expect("there is no file to load");

    assert_eq!(live.load_error(key), Some(refused));
    assert!(unloaded(&live, key));
    std::fs::rename(&aside, &path).unwrap();
    let agent = live.load(key).expect("the run loads");
    assert_eq!(live.load_error(key), None);

    add_rich_turn(&mut *agent.lock().await);
    drop(agent);
    assert_eq!(live.try_unload(key), Unload::Done);
    std::fs::remove_dir_all(crate::attachment_store::blob_dir(&path)).unwrap();
    let refused = live.load(key).err().expect("its attachment is gone");
    assert!(refused.contains("attachments are lost"), "{refused}");
}

/// The private folders of run `key`'s agent, loaded if need be.
async fn folders(
    live: &crate::AgentRegistry,
    key: u64,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let agent = live.load(key).expect("the run loads");
    let agent = agent.lock().await;
    JailDirs::of_for_test(&agent)
        .expect("a jailed run has folders")
        .paths()
}

/// A jailed run comes back with the private folders it had.
#[tokio::test]
async fn a_jailed_run_comes_back_with_its_folders() {
    let run = unloaded_run(Kind::Jailed, Vec::new()).await;
    let (live, key) = (run.live.clone(), run.key);
    let first = folders(&live, key).await;
    assert_eq!(live.try_unload(key), Unload::Done);

    assert_eq!(folders(&live, key).await, first);
}

/// A run cancelled in the middle of a turn is saved once its worker has ended,
/// with the prompt it was working on, and leaves memory.
#[tokio::test]
async fn a_cancelled_run_is_saved_and_unloaded() {
    use hrdr_tools::Tool;
    let run = SettledRun::spawn(Kind::Plain, vec![MockResp::Hang]).await;
    let SettledRun {
        agent,
        live,
        key,
        ctx,
        bg_handles,
        requests,
        ..
    } = run;
    let weak = agent.downgrade();
    drop(agent);
    send(&live, key, "the cancelled prompt");
    wait_for("the stalled request", || {
        requests.lock().unwrap().len() == 3
    })
    .await;
    let bg_id = live.with(|v| v[0].bg_id.expect("a delegated run is named"));

    TaskCancelTool {
        bg_handles,
        live: live.clone(),
    }
    .execute(json!({"id": bg_id}), &ctx)
    .await
    .unwrap();

    wait_for("the unload", || unloaded(&live, key)).await;
    assert!(weak.upgrade().is_none(), "the agent is dropped");
    let agent = live.load(key).expect("a cancelled run loads");
    let history = format!("{:?}", agent.lock().await.messages_owned());
    assert!(history.contains("the cancelled prompt"), "{history}");
}

/// A run that panicked is saved and leaves memory like any other.
#[tokio::test]
async fn a_panicked_run_is_saved_and_unloaded() {
    let run = SettledRun::spawn(Kind::Plain, vec![report(PANIC_FOR_TEST)]).await;
    let SettledRun {
        agent,
        live,
        key,
        ctx,
        ..
    } = run;
    let weak = agent.downgrade();
    drop(agent);
    send(&live, key, "the fatal prompt");

    wait_for("the unload after the panic", || {
        live.with(|v| v[0].retention.linger.is_none()) && unloaded(&live, key)
    })
    .await;

    assert!(weak.upgrade().is_none(), "the agent is dropped");
    drop(ctx);
}
