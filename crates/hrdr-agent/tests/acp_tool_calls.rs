//! End-to-end tests for ACP tool-call normalization and plan reconciliation.

extern crate hrdr_test_support;

mod common;

use std::sync::Arc;

use common::{
    acp_agent_config,
    handle_init_and_session_new,
    make_duplex_pair,
    read_json_line,
    send_json_line,
};
use hrdr_agent::{
    Agent,
    AgentEvent,
    Envelope,
    Mailbox,
    Steer,
};
use hrdr_tools::SandboxMode;
use serde_json::{
    Value,
    json,
};

#[tokio::test]
async fn acp_tool_call_kinds_map_to_canonical_tool_names() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);

    let cases = [
        ("read", "Read Cargo.toml", "read"),
        ("edit", "Edit file", "edit"),
        ("delete", "Delete file", "edit"),
        ("move", "Move file", "edit"),
        ("search", "Search code", "grep"),
        ("execute", "Run tests", "shell"),
        ("fetch", "Fetch page", "fetch"),
        ("think", "Think hard", "think"),
        ("switch_mode", "Switch mode", "switch_mode"),
        ("other", "Do something", "tool"),
        ("Custom_Kind", "Custom prose", "custom_kind"),
    ];

    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-kinds", "model-a").await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        for (idx, (kind, title, _)) in cases.iter().enumerate() {
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "sess-kinds",
                        "update": {
                            "sessionUpdate": "tool_call",
                            "toolCallId": format!("kind-{idx}"),
                            "title": title,
                            "kind": kind,
                            "status": "completed"
                        }
                    }
                }),
            )
            .await;
        }
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-kinds",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "kind-none",
                        "title": "No kind prose",
                        "status": "completed"
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("map kinds")));
    let mut events = Vec::new();
    agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect("turn succeeds");

    for (idx, (kind, title, expected)) in cases.iter().enumerate() {
        let id = format!("kind-{idx}");
        let start = events
            .iter()
            .find_map(|e| match e {
                AgentEvent::ToolStart {
                    id: event_id, name, ..
                } if event_id.as_str() == id => Some(name.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("ToolStart for {id} ({kind})"));
        assert_eq!(start, *expected, "{kind} ToolStart name");
        assert_ne!(start, *title, "{kind} must not use the title as name");
        let end = events
            .iter()
            .find_map(|e| match e {
                AgentEvent::ToolEnd {
                    id: event_id, name, ..
                } if event_id.as_str() == id => Some(name.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("ToolEnd for {id} ({kind})"));
        assert_eq!(end, *expected, "{kind} ToolEnd name");
    }
    for event in [
        events.iter().find_map(|e| match e {
            AgentEvent::ToolStart { id, name, .. } if id == "kind-none" => Some(name.clone()),
            _ => None,
        }),
        events.iter().find_map(|e| match e {
            AgentEvent::ToolEnd { id, name, .. } if id == "kind-none" => Some(name.clone()),
            _ => None,
        }),
    ] {
        assert_eq!(event.as_deref(), Some("tool"), "absent kind");
    }

    server.await.expect("server task clean");
}

#[tokio::test]
async fn acp_tool_call_update_without_prior_tool_call_is_normalized() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-update", "model-a")
            .await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-update",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "update-only",
                        "title": "Search repository",
                        "kind": "search",
                        "status": "in_progress",
                        "rawInput": { "pattern": "needle" },
                        "locations": [{ "path": "src/lib.rs", "line": 4 }]
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-update",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "update-only",
                        "title": "Different prose title",
                        "status": "completed",
                        "rawOutput": "found"
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("update only")));
    let mut events = Vec::new();
    agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect("turn succeeds");

    let (name, args) = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolStart { id, name, args } if id == "update-only" => {
                Some((name.clone(), args.clone()))
            }
            _ => None,
        })
        .expect("update-only ToolStart");
    assert_eq!(name, "grep");
    let args: Value = serde_json::from_str(&args).expect("normalized args JSON");
    assert_eq!(args["pattern"], "needle");
    assert_eq!(args["path"], "src/lib.rs");
    assert_eq!(args["title"], "Search repository");
    assert_eq!(args["locations"], "src/lib.rs:4");
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolEnd { id, name, result, ok: true, .. }
            if id == "update-only" && name == "grep" && result == "found"
    )));

    server.await.expect("server task clean");
}

#[tokio::test]
async fn acp_existing_call_keeps_first_event_canonical_name_when_update_names_kind() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-keep", "model-a").await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-keep",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "keep-name",
                        "title": "Prose opening title",
                        "status": "in_progress"
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-keep",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "keep-name",
                        "title": "Run tests prose",
                        "kind": "execute",
                        "status": "completed",
                        "rawInput": { "command": "cargo test" },
                        "rawOutput": "ok"
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("keep name")));
    let mut events = Vec::new();
    agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect("turn succeeds");

    let starts: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolStart { id, name, .. } if id == "keep-name" => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(starts, vec!["tool".to_string()], "exactly one ToolStart");
    let start_args = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolStart { id, args, .. } if id == "keep-name" => Some(args.clone()),
            _ => None,
        })
        .expect("keep-name ToolStart args");
    assert!(
        !start_args.contains("cargo test"),
        "later update rawInput must not rewrite ToolStart args: {start_args}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolStart { id, name, args }
            if id == "keep-name"
                && name == "tool"
                && args.contains("\"title\":\"Prose opening title\"")
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolEnd { id, name, result, ok: true, .. }
            if id == "keep-name" && name == "tool" && result == "ok"
    )));
    for event in &events {
        if let AgentEvent::ToolStart { id, name, .. } | AgentEvent::ToolEnd { id, name, .. } = event
            && id == "keep-name"
        {
            assert_ne!(name.as_str(), "Prose opening title");
            assert_ne!(name.as_str(), "Run tests prose");
            assert_ne!(name.as_str(), "execute");
        }
    }

    server.await.expect("server task clean");
}

#[tokio::test]
async fn acp_plan_updates_reconcile_todos_and_ids_across_repeated_plans() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-plan", "model-a").await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-plan",
                    "update": {
                        "sessionUpdate": "plan",
                        "entries": [
                            { "content": "Read file", "status": "completed" },
                            { "content": "Apply patch", "status": "in_progress" },
                            { "content": "Verify", "status": "pending" }
                        ]
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-plan",
                    "update": {
                        "sessionUpdate": "plan",
                        "entries": [
                            { "content": "Apply patch", "status": "completed" },
                            { "content": "Verify", "status": "in_progress" },
                            { "content": "Ship", "status": "pending" },
                            { "content": "Verify", "status": "pending" }
                        ]
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("reconcile plan")));
    let mut events = Vec::new();
    agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect("turn succeeds");

    let updates: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::TodoUpdated(list) => Some(list.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(updates.len(), 2);
    let first_ids: Vec<u64> = updates[0].iter().map(|t| t.id).collect();
    assert_eq!(first_ids, vec![1, 2, 3]);
    let second_ids: Vec<u64> = updates[1].iter().map(|t| t.id).collect();
    assert_eq!(second_ids, vec![2, 3, 4, 5]);
    let first_max = *first_ids.iter().max().expect("first plan ids");
    assert!(
        second_ids[2] > first_max,
        "new ids mint above the prior maximum: {second_ids:?} vs {first_max}"
    );
    assert_ne!(
        second_ids[1], second_ids[3],
        "duplicate content gets a distinct id"
    );
    assert_eq!(updates[1][0].content, "Apply patch");
    assert_eq!(updates[1][0].status, "completed");
    assert_eq!(updates[1][1].content, "Verify");
    assert_eq!(updates[1][1].status, "in_progress");
    assert_eq!(updates[1][2].content, "Ship");
    assert_eq!(updates[1][2].status, "pending");
    assert_eq!(updates[1][3].content, "Verify");
    assert_eq!(updates[1][3].status, "pending");

    let todos = agent.todos().lock().unwrap().clone();
    assert_eq!(todos.len(), updates[1].len());
    for (todo, expected) in todos.iter().zip(&updates[1]) {
        assert_eq!(todo.id, expected.id);
        assert_eq!(todo.content, expected.content);
        assert_eq!(todo.status, expected.status);
    }

    server.await.expect("server task clean");
}
