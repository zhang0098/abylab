//! Cross-layer regressions: acknowledged host mutations are durable, and live
//! settings changes retain the parent's writer, identity and child controls.
mod common;
#[path = "session_lifecycle/goal_controls.rs"]
mod goal_controls;

use abycore::{GoalStatus, SessionSnapshot, SessionStore};
use abylab_backend::{Cmd, CtlEvent, DriverConfig, Event, TurnLimits, UiEvent};
use common::{MockServer, Reply, single_call_reply, text_body};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

struct Live {
    handle: Option<abylab_backend::driver::DriverHandle>,
    rx: mpsc::Receiver<Event>,
    workspace: PathBuf,
}
impl Live {
    fn start(server: &MockServer) -> Self {
        Self::start_with_setup(server, |_| {})
    }
    fn start_with_setup(server: &MockServer, setup: impl FnOnce(&std::path::Path)) -> Self {
        Self::start_with_limits_and_setup(
            server,
            TurnLimits {
                continuations: 1,
                ..Default::default()
            },
            setup,
        )
    }
    fn start_with_limits_and_setup(
        server: &MockServer,
        limits: TurnLimits,
        setup: impl FnOnce(&std::path::Path),
    ) -> Self {
        static NEXT_WORKSPACE: AtomicUsize = AtomicUsize::new(0);
        let serial = NEXT_WORKSPACE.fetch_add(1, Ordering::Relaxed);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!(
            "aby-session-regression-{}-{unique}-{serial}",
            std::process::id()
        ));
        std::fs::create_dir_all(&workspace).unwrap();
        setup(&workspace);
        let (tx, rx) = mpsc::channel();
        let handle = abylab_backend::driver::spawn(
            DriverConfig {
                messages: Default::default(),
                web: Default::default(),
                session_id: "session".into(),
                resume: None,
                sessions_root: None,
                home: Some(workspace.join("home").to_string_lossy().into_owned()),
                workspace: workspace.to_string_lossy().into_owned(),
                model: "deepseek-flash".into(),
                reasoning: "off".into(),
                permission: None,
                max_tokens: None,
                api_key: Some("fixture-key".into()),
                base_url: Some(server.base_url.clone()),
                limits,
                compaction: None,
            },
            move |event| {
                let _ = tx.send(event);
            },
        )
        .unwrap();
        let live = Self {
            handle: Some(handle),
            rx,
            workspace,
        };
        live.wait(|e| matches!(e, Event::Ctl(CtlEvent::SessionBound { .. })));
        live
    }
    fn send(&self, cmd: Cmd) {
        self.handle.as_ref().unwrap().send(cmd);
    }
    fn wait(&self, predicate: impl Fn(&Event) -> bool) -> Event {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let event = self
                .rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("driver event deadline");
            if let Event::PermissionAsk { reply, .. } = event {
                let _ = reply.send(abylab_backend::PermissionReply::Selected("allow".into()));
                continue;
            }
            if predicate(&event) {
                return event;
            }
            assert!(
                !matches!(
                    &event,
                    Event::Ctl(
                        CtlEvent::Error(_)
                            | CtlEvent::TuiOpFailed(_)
                            | CtlEvent::SessionSwitchFailed(_)
                    )
                ),
                "unexpected failure: {event:?}"
            );
        }
    }
    fn done(&self, prefix: &str) {
        self.wait(|e| matches!(e, Event::Ctl(CtlEvent::TuiOpDone(s)) if s.starts_with(prefix)));
    }
    fn prompt(&self, text: &str) {
        self.send(Cmd::Prompt { text: text.into() });
        self.wait(|e| matches!(e, Event::Ui(UiEvent::TurnEnd { session, kind, .. }) if session == "session" && kind.as_str() == "completed"));
    }
    fn snapshot(&self) -> SessionSnapshot {
        SessionStore::new(&self.workspace)
            .unwrap()
            .load("session")
            .unwrap()
            .1
    }
}
impl Drop for Live {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.shutdown();
            drop(handle);
        }
        let _ = std::fs::remove_dir_all(&self.workspace);
    }
}

#[test]
fn child_with_its_own_host_policy_inherits_workspace_instructions() {
    let server = MockServer::start(vec![
        Reply::sse(single_call_reply(
            "spawn",
            "subagent",
            r#"{"description":"child","prompt":"child task"}"#,
        )),
        Reply::sse(text_body("second", "done")),
        Reply::sse(text_body("third", "done")),
    ]);
    let live = Live::start_with_setup(&server, |workspace| {
        std::fs::write(workspace.join("AGENTS.md"), "CHILD_MUST_SEE_THIS_RULE").unwrap();
    });
    live.send(Cmd::Prompt {
        text: "delegate the task".into(),
    });
    let parent_done = std::cell::Cell::new(false);
    let child_done = std::cell::Cell::new(false);
    live.wait(|event| {
        if matches!(event, Event::Ui(UiEvent::TurnEnd { session, kind, .. }) if session == "session" && kind.as_str() == "completed") {
            parent_done.set(true);
        }
        if matches!(event, Event::Ui(UiEvent::SubagentFinished { .. })) {
            child_done.set(true);
        }
        parent_done.get() && child_done.get()
    });
    let requests = server.bodies();
    assert_eq!(requests.len(), 3, "parent, child and parent continuation");
    for request in &requests {
        assert_eq!(request.matches("CHILD_MUST_SEE_THIS_RULE").count(), 1);
    }
}

#[test]
fn workspace_instructions_survive_compaction_and_reload_on_resume_without_polluting_history() {
    let server = MockServer::start(vec![
        Reply::sse(text_body("first", &"answer ".repeat(400))),
        Reply::sse(text_body("summary", "short task summary")),
        Reply::sse(text_body("compacted", "done")),
        Reply::sse(text_body("changed", "done")),
        Reply::sse(text_body("removed", "done")),
    ]);
    let live = Live::start_with_setup(&server, |workspace| {
        std::fs::create_dir_all(workspace.join("home")).unwrap();
        std::fs::write(workspace.join("home/AGENTS.md"), "GLOBAL_RULE_MARKER").unwrap();
        std::fs::write(workspace.join("AGENTS.md"), "PROJECT_RULE_OLD").unwrap();
    });
    let task = "USER_TASK ".repeat(200);
    live.prompt(&task);
    let store = SessionStore::new(&live.workspace).unwrap();
    let snapshot = store.load("session").unwrap().1;
    assert!(store.title_of("session").unwrap().starts_with("USER_TASK"));
    assert!(
        !serde_json::to_string(&snapshot.items)
            .unwrap()
            .contains("PROJECT_RULE_OLD")
    );
    assert!(!snapshot.system_prompt.contains("PROJECT_RULE_OLD"));
    live.send(Cmd::Compact);
    live.done("compacted");
    live.prompt("after compaction");

    let switch_sequence = std::cell::Cell::new(0);
    let resume = || {
        switch_sequence.set(switch_sequence.get() + 1);
        let other = format!("other-{}", switch_sequence.get());
        live.send(Cmd::NewSession {
            session_id: other.clone(),
        });
        live.wait(|e| matches!(e, Event::Ctl(CtlEvent::SessionBound { session_id, .. }) if session_id == &other));
        live.send(Cmd::Resume {
            session_id: "session".into(),
        });
        live.wait(|e| matches!(e, Event::Ctl(CtlEvent::SessionBound { session_id, .. }) if session_id == "session"));
    };
    std::fs::write(live.workspace.join("AGENTS.md"), "PROJECT_RULE_NEW").unwrap();
    resume();
    live.prompt("after file update");
    std::fs::remove_file(live.workspace.join("AGENTS.md")).unwrap();
    std::fs::remove_file(live.workspace.join("home/AGENTS.md")).unwrap();
    resume();
    live.prompt("after removal");
    let requests = server.bodies();
    assert_eq!(requests.len(), 5);
    for request in &requests[..3] {
        let body: serde_json::Value = serde_json::from_str(request).unwrap();
        assert_eq!(
            body["messages"]
                .to_string()
                .matches("PROJECT_RULE_OLD")
                .count(),
            1
        );
        assert_eq!(
            body["messages"]
                .to_string()
                .matches("GLOBAL_RULE_MARKER")
                .count(),
            1
        );
        assert!(!body["system"].to_string().contains("PROJECT_RULE_OLD"));
    }
    assert!(requests[3].contains("PROJECT_RULE_NEW"));
    assert!(requests[3].contains("GLOBAL_RULE_MARKER"));
    assert!(!requests[3].contains("PROJECT_RULE_OLD"));
    assert!(!requests[4].contains("PROJECT_RULE_"));
    assert!(!requests[4].contains("GLOBAL_RULE_MARKER"));
    assert!(requests[4].contains("Earlier file-sourced workspace instruction baselines"));
}

#[test]
fn settings_changes_preserve_the_writer_and_child_control_identity() {
    let server = MockServer::start(vec![
        Reply::sse(single_call_reply(
            "spawn",
            "subagent",
            r#"{"description":"child","prompt":"child task"}"#,
        )),
        Reply::sse(text_body("child", "CHILD_RESULT")),
        Reply::sse(text_body("parent", "delegated")),
        Reply::dynamic(|raw| {
            // The user passes the id received from the actual child-start event.
            let body: serde_json::Value = serde_json::from_str(raw).unwrap();
            let messages = body["messages"].as_array().unwrap();
            let text = messages.last().unwrap()["content"][0]["text"]
                .as_str()
                .unwrap();
            let id = text.strip_prefix("collect ").unwrap();
            Reply::sse(single_call_reply(
                "collect",
                "wait_agent",
                &serde_json::json!({"agent_id":id}).to_string(),
            ))
        }),
        Reply::sse(text_body("collected", "collected child")),
        Reply::sse(text_body("resumed", "resumed after switching away")),
    ]);
    let live = Live::start(&server);
    live.send(Cmd::Prompt {
        text: "delegate".into(),
    });
    let event = live.wait(|e| matches!(e, Event::Ui(UiEvent::SubagentStarted { .. })));
    let Event::Ui(UiEvent::SubagentStarted { child, parent, .. }) = event else {
        unreachable!()
    };
    assert_eq!(
        parent, "session",
        "route the event to the durable UI session"
    );
    live.wait(|e| matches!(e, Event::Ui(UiEvent::TurnEnd { session, kind, .. }) if session == "session" && kind.as_str() == "completed"));
    live.send(Cmd::SetPermission {
        preset: "read-only".into(),
    });
    // A switch reports its facts (and rebuilds the local tools) without an
    // op-done echo, so the echoed preset is the barrier here.
    live.wait(
        |e| matches!(e, Event::Ui(UiEvent::PermissionPreset { preset, .. }) if preset == "read-only"),
    );
    live.send(Cmd::SetApiKey {
        key: Some("rotated-fixture-key".into()),
    });
    live.done("api key set");
    live.prompt(&format!("collect {child}"));
    let stored = live.snapshot();
    assert!(stored.items.iter().any(|item| matches!(item, abycore::Item::FunctionCallOutput { call_id, output, is_error: false, .. } if call_id == "collect" && output.contains("CHILD_RESULT"))), "the live parent must still be authorized to collect its child");
    live.send(Cmd::NewSession {
        session_id: "other".into(),
    });
    live.wait(|e| matches!(e, Event::Ctl(CtlEvent::SessionBound { session_id, .. }) if session_id == "other"));
    live.send(Cmd::Resume {
        session_id: "session".into(),
    });
    live.wait(|e| matches!(e, Event::Ctl(CtlEvent::SessionBound { session_id, .. }) if session_id == "session"));
    live.prompt("continue restored session");
    assert_eq!(
        server.bodies().len(),
        6,
        "children retained by the manager must not hold an abandoned writer"
    );
}

#[test]
fn compact_and_goal_commands_are_durable_before_the_success_event() {
    let server = MockServer::start(vec![
        Reply::sse(text_body("first", &"answer ".repeat(800))),
        Reply::sse(text_body("summary1", &"checkpoint detail ".repeat(30))),
        Reply::sse(text_body("summary2", "merged checkpoint")),
        Reply::sse(text_body("goal", "one round")),
    ]);
    let live = Live::start(&server);
    live.prompt(&"original history ".repeat(900));
    live.send(Cmd::Compact);
    live.done("compacted");
    assert_eq!(live.snapshot().compactions.len(), 1);
    live.send(Cmd::Compact);
    live.done("compacted");
    let saved = live.snapshot();
    assert_eq!(
        saved.compactions.len(),
        1,
        "replace the previous checkpoint"
    );
    assert_eq!(saved.compactions[0].summary, "merged checkpoint");
    let requests = server.bodies();
    assert!(requests[2].contains("checkpoint detail"));
    assert!(!requests[2].contains("original history"));
    live.send(Cmd::Goal {
        arg: "@1 finish requested work".into(),
    });
    live.wait(|e| matches!(e, Event::Ctl(CtlEvent::TuiOpFailed(s)) if s.starts_with("goal rounds exhausted")));
    live.done("goal settled");
    assert_eq!(live.snapshot().goal.unwrap().status, GoalStatus::Blocked);
    for (command, status) in [
        ("pause", GoalStatus::Paused),
        ("complete", GoalStatus::Complete),
    ] {
        live.send(Cmd::Goal {
            arg: command.into(),
        });
        live.done("goal →");
        assert_eq!(live.snapshot().goal.unwrap().status, status);
    }
    live.send(Cmd::Goal {
        arg: "clear".into(),
    });
    live.done("goal cleared");
    assert!(live.snapshot().goal.is_none());
}

#[test]
fn manual_and_overflow_summaries_are_interruptible_and_keep_history() {
    for overflow in [false, true] {
        let mut replies = vec![Reply::sse(text_body("first", &"answer ".repeat(1200)))];
        if overflow {
            replies.push(Reply::error(400, "context_length_exceeded"));
        }
        replies.push(Reply::sse(text_body("summary", "summary")).delayed(Duration::from_secs(2)));
        let server = MockServer::start(replies);
        let live = Live::start(&server);
        live.prompt(&"original history ".repeat(900));
        if overflow {
            live.send(Cmd::Prompt {
                text: "next prompt".into(),
            });
        } else {
            live.send(Cmd::Compact);
        }
        live.wait(|e| matches!(e, Event::Ui(UiEvent::SessionStatus { session, running: true }) if session == "session"));
        let expected = if overflow { 3 } else { 2 };
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.bodies().len() < expected {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let now = Instant::now();
        live.handle.as_ref().unwrap().interrupt();
        if overflow {
            live.wait(|e| matches!(e, Event::Ui(UiEvent::TurnEnd { session, kind, .. }) if session == "session" && kind.as_str() == "interrupted"));
        } else {
            live.wait(
                |e| matches!(e, Event::Ctl(CtlEvent::TuiOpFailed(s)) if s.contains("cancelled")),
            );
        }
        assert!(now.elapsed() < Duration::from_secs(1));
        let snapshot = live.snapshot();
        assert!(snapshot.compactions.is_empty());
        assert_eq!(
            snapshot.requests.len(),
            expected,
            "persist the interrupted request ledger too"
        );
    }
}

/// A tool call runs under its own budget, which no run-level limit clips: the
/// call is stopped by the deadline it owns, the model is handed the result, and
/// the turn goes on to the next request.
#[cfg(unix)]
#[test]
fn a_tool_stopped_at_its_budget_is_reported_and_never_replayed() {
    let server = MockServer::start(vec![
        Reply::sse(single_call_reply(
            "slow-call",
            "bash",
            r#"{"command":"sleep 30","description":"Outlive the tool budget"}"#,
        )),
        Reply::sse(text_body("done", "answered")),
    ]);
    let live = Live::start_with_limits_and_setup(
        &server,
        TurnLimits {
            tool_timeout: Duration::from_secs(1),
            ..Default::default()
        },
        |_| {},
    );
    live.prompt("run a slow tool");

    let snapshot = live.snapshot();
    let outputs: Vec<_> = snapshot
        .items
        .iter()
        .filter_map(|item| match item {
            abycore::Item::FunctionCallOutput {
                call_id, output, ..
            } if call_id == "slow-call" => Some(output.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(outputs.len(), 1, "the call is answered exactly once");
    assert!(outputs[0].contains("timed out"), "{}", outputs[0]);
    assert!(!snapshot.needs_response, "the turn finished");
    assert_eq!(server.bodies().len(), 2, "the turn continued to the model");
    assert!(
        server.bodies()[1].contains("timed out"),
        "the model reads the result instead of the call being replayed"
    );
}

/// A stalled segment stops the turn, not the session: Esc lands in the gap
/// before the driver's next attempt, and that attempt never ships. The one
/// second window is the host's own, the shape a caller gets when it sets
/// `TurnLimits::run_timeout`.
#[test]
fn interrupting_a_stalled_segment_saves_the_turn_without_retrying() {
    let server = MockServer::start(vec![
        Reply::sse(text_body("first", "late answer")).delayed(Duration::from_secs(3)),
        Reply::sse(text_body("second", "answer")),
    ]);
    let live = Live::start_with_limits_and_setup(
        &server,
        TurnLimits {
            run_timeout: Some(Duration::from_secs(1)),
            continuations: 3,
            ..Default::default()
        },
        |_| {},
    );
    live.send(Cmd::Prompt {
        text: "take your time".into(),
    });
    live.wait(|event| matches!(event, Event::Ui(UiEvent::TurnStart { .. })));
    // The answer is three seconds out and the window is one: by the time Esc
    // arrives the segment has stalled, and the driver is either counting down
    // the window or the one-second wait before its next attempt. Both are
    // interruptible, and neither may ship a second request.
    std::thread::sleep(Duration::from_millis(1200));
    let started = Instant::now();
    live.handle.as_ref().unwrap().interrupt();
    live.wait(
        |event| matches!(event, Event::Ui(UiEvent::TurnEnd { kind, .. }) if kind.as_str() == "interrupted"),
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(server.bodies().len(), 1, "Esc prevents the next request");

    let snapshot = live.snapshot();
    assert!(snapshot.needs_response, "the user can resume later");
    assert_eq!(snapshot.requests.len(), 1);
}

/// `/resume` while a turn runs: the listing is a store read with nothing to do
/// with the agent, so it must answer mid-turn instead of queuing behind the
/// model request (the picker used to stay empty until the turn ended).
#[test]
fn session_listing_answers_while_a_turn_is_running() {
    let server = MockServer::start(vec![
        // The turn stays open long enough that a queued listing could not
        // possibly win the race: its answer is three seconds out.
        Reply::sse(text_body("first", "the answer")).delayed(Duration::from_secs(3)),
    ]);
    let live = Live::start(&server);
    live.send(Cmd::Prompt {
        text: "take your time".into(),
    });
    live.wait(|event| matches!(event, Event::Ui(UiEvent::TurnStart { .. })));

    live.send(Cmd::ListSessions { prefix: None });
    // Two events can arrive: the listing, or the end of the turn that was
    // supposed to hold it back. Whichever lands first tells the story.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut listed = false;
    loop {
        let event = live
            .rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("driver event deadline");
        match event {
            Event::Ctl(CtlEvent::SessionList { prefix, .. }) => {
                assert_eq!(prefix, None);
                listed = true;
                break;
            }
            Event::Ui(UiEvent::TurnEnd { .. }) => break,
            _ => {}
        }
    }
    assert!(listed, "the listing must beat the end of the turn");

    // Leave the run clean: the turn still finishes and persists normally.
    live.wait(
        |event| matches!(event, Event::Ui(UiEvent::TurnEnd { kind, .. }) if kind.as_str() == "completed"),
    );
    assert!(
        live.snapshot()
            .items
            .iter()
            .any(|item| { matches!(item, abycore::Item::Message { .. }) })
    );
}

/// The `/model` picker's live catalog is another read-only query: asking for
/// it mid-turn must not wait behind the turn either (the picker opens on its
/// stock rows either way, but the provider's listing used to arrive only after
/// the turn ended).
#[test]
fn model_catalog_answers_while_a_turn_is_running() {
    let server = MockServer::start(vec![
        // The turn parks in a slow tool call: the loop is busy, the fixture
        // free to serve the catalog request.
        Reply::sse(single_call_reply(
            "slow-call",
            "bash",
            r#"{"command":"sleep 3","description":"Hold the turn open"}"#,
        )),
        // The provider's listing, fetched while that tool runs.
        Reply::status(200).body(r#"{"data":[{"id":"deepseek-v4-pro"}]}"#),
        // The turn's own next request, once the tool returns.
        Reply::sse(text_body("second", "done")),
    ]);
    let live = Live::start(&server);
    live.send(Cmd::Prompt {
        text: "hold the turn open".into(),
    });
    live.wait(|event| {
        matches!(event, Event::Ui(UiEvent::ToolStarted { call_id, .. }) if call_id == "slow-call")
    });

    live.send(Cmd::FetchCatalog);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut listed = None;
    loop {
        let event = live
            .rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("driver event deadline");
        match event {
            Event::Ctl(CtlEvent::Catalog { models }) => {
                listed = Some(models);
                break;
            }
            Event::Ui(UiEvent::TurnEnd { .. }) => break,
            _ => {}
        }
    }
    let models = listed.expect("the catalog must beat the end of the turn");
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["deepseek-v4-pro"]
    );

    live.wait(
        |event| matches!(event, Event::Ui(UiEvent::TurnEnd { kind, .. }) if kind.as_str() == "completed"),
    );
}

/// `/delete`: the session's snapshot log and its queued prompts are removed
/// for good, and a fresh session takes over under a new id. The delete lands
/// at the turn boundary ahead of the queued item it also removes.
#[test]
fn delete_removes_the_session_files_and_binds_a_fresh_session() {
    let server = MockServer::start(vec![
        // The first turn holds the driver open long enough to queue behind it.
        Reply::sse(text_body("first", "hello")).delayed(Duration::from_millis(200)),
        Reply::sse(text_body("second", "again")),
    ]);
    let live = Live::start(&server);
    let store = SessionStore::new(&live.workspace).unwrap();
    live.send(Cmd::Prompt {
        text: "first".into(),
    });
    live.wait(|event| matches!(event, Event::Ui(UiEvent::TurnStart { .. })));
    live.send(Cmd::QueueForSession {
        session_id: "session".into(),
        item_id: 7,
        text: "queued behind the turn".into(),
    });
    live.wait(
        |event| matches!(event, Event::Ctl(CtlEvent::Queue { items, .. }) if items.len() == 1),
    );
    let queue_file = queued_file(&live.workspace, "session");
    assert!(queue_file.exists(), "the queued prompt is on disk");

    live.send(Cmd::DeleteSession {
        session_id: "session".into(),
    });
    let event = live.wait(|event| {
        matches!(event, Event::Ctl(CtlEvent::SessionBound { session_id, .. }) if session_id != "session")
    });
    let Event::Ctl(CtlEvent::SessionBound {
        session_id: next,
        notice,
        ..
    }) = event
    else {
        unreachable!()
    };
    assert!(
        notice.unwrap_or_default().contains("deleted"),
        "the bind names the deletion"
    );
    assert!(store.load("session").is_err(), "the snapshot log is gone");
    assert!(!queue_file.exists(), "the queued prompt went with it");
    assert!(
        store.list().unwrap().iter().all(|row| row.id != "session"),
        "nothing left to resume"
    );

    // The replacement session works and persists on its own id.
    live.send(Cmd::Prompt {
        text: "again".into(),
    });
    live.wait(|event| matches!(event, Event::Ui(UiEvent::TurnEnd { session, kind, .. }) if *session == next && kind.as_str() == "completed"));
    let fresh = store.load(&next).unwrap().1;
    let mut expected = abycore::Item::user("again");
    if let abycore::Item::Message { id, .. } = &mut expected {
        *id = fresh.items[0].id().map(str::to_string);
    }
    assert!(expected.id().is_some());
    assert_eq!(
        fresh.items[0], expected,
        "the fresh session starts with its own history"
    );
    assert!(
        !serde_json::to_string(&fresh.items)
            .unwrap()
            .contains("first"),
        "nothing of the deleted session leaked into the replacement"
    );
    assert!(
        store.load("session").is_err(),
        "no write resurrected the deleted log"
    );
    assert_eq!(
        server.bodies().len(),
        2,
        "the queued prompt died with its session instead of shipping"
    );
}

/// Where `queue_store` puts a session's durable queue, recomputed from its
/// public contract (workspace sha256 partition + escaped id).
fn queued_file(workspace: &std::path::Path, session: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let key: String = Sha256::digest(workspace.to_string_lossy().as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    workspace
        .join("home/queued")
        .join(key)
        .join(format!("{session}.json"))
}

/// Only the active session is deletable: a stale id must not remove a log the
/// driver is not holding (that session belongs to whoever holds it).
#[test]
fn delete_refuses_a_session_that_is_not_active() {
    let server = MockServer::start(vec![Reply::sse(text_body("first", "hello"))]);
    let live = Live::start(&server);
    live.prompt("first");
    live.send(Cmd::DeleteSession {
        session_id: "someone-else".into(),
    });
    live.wait(|event| {
        matches!(event, Event::Ctl(CtlEvent::SessionSwitchFailed(message)) if message.contains("not the active session"))
    });
    assert!(
        SessionStore::new(&live.workspace)
            .unwrap()
            .load("session")
            .is_ok(),
        "the refused delete left the active session alone"
    );
}

/// Mid-session `/model` and `/effort` mutate the live agent in place: history
/// and file read observations (`LocalSession`) survive, the previous model's
/// thinking signatures stay in the durable history but are withheld from the
/// new model's requests, and switching still works after `/logout` clears the
/// stored key.
#[test]
fn mid_session_model_and_effort_switch_preserves_observations_and_withholds_signatures() {
    let server = MockServer::start(vec![
        // Turn 1: read note.txt, then answer with signed thinking.
        Reply::sse(single_call_reply(
            "call-read",
            "read",
            r#"{"file_path":"note.txt"}"#,
        )),
        Reply::sse(common::thinking_text_body(
            "m1",
            "deep thought",
            "sig-flash",
            "read ok",
        )),
        // Turn 2 (after /model + /effort): edit note.txt directly — only succeeds
        // if LocalSession survived the switch — then finish.
        Reply::sse(single_call_reply(
            "call-edit",
            "edit",
            r#"{"file_path":"note.txt","old_string":"before","new_string":"after"}"#,
        )),
        Reply::sse(text_body("m2", "edited")),
    ]);
    let live = Live::start_with_setup(&server, |workspace| {
        std::fs::write(workspace.join("note.txt"), "before\n").unwrap();
    });

    live.prompt("read note.txt");

    // Switch model + effort mid-session.
    live.send(Cmd::SetModel {
        model: Some("deepseek-v4-pro".into()),
        effort: Some("max".into()),
    });
    live.done("model → deepseek-v4-pro · effort max");
    let bound = live.wait(|e| matches!(e, Event::Ctl(CtlEvent::SessionBound { .. })));
    assert!(matches!(
        bound,
        Event::Ctl(CtlEvent::SessionBound {
            model: Some(ref m),
            effort: Some(ref e),
            ..
        }) if m == "deepseek-v4-pro" && e == "max"
    ));

    // Durable snapshot reflects the switch and keeps the signature tagged with
    // the model that produced it, so switching back can replay it.
    let saved = live.snapshot();
    assert_eq!(saved.model.model, "deepseek-v4-pro");
    assert_eq!(saved.model.reasoning, abycore::ReasoningEffort::Max);
    assert!(
        saved.items.iter().any(|item| matches!(
            item,
            abycore::Item::Reasoning {
                signature: Some(sig),
                ..
            } if sig.value == "sig-flash" && sig.model == "deepseek-flash"
        )),
        "thinking signature kept in history, tagged with its model"
    );

    // Turn 2 rides the new model & effort, replays history without the foreign
    // signature, and edits note.txt without re-reading it.
    live.prompt("edit note.txt");
    assert_eq!(
        std::fs::read_to_string(live.workspace.join("note.txt")).unwrap(),
        "after\n",
        "LocalSession read observation survived the mid-session model switch"
    );
    let bodies = server.bodies();
    let third: serde_json::Value = serde_json::from_str(&bodies[2]).unwrap();
    assert_eq!(third["model"], "deepseek-v4-pro");
    assert_eq!(third["output_config"]["effort"], "max");
    assert!(bodies[2].contains("deep thought"), "thinking prose kept");
    assert!(
        !bodies[2].contains("sig-flash"),
        "foreign thinking signature withheld from the next request"
    );

    // Even after /logout clears api_key, an in-place /effort switch still works.
    live.send(Cmd::SetApiKey { key: None });
    live.done("api key cleared");
    live.send(Cmd::SetModel {
        model: None,
        effort: Some("low".into()),
    });
    live.done("model → deepseek-v4-pro · effort low");
    let after_logout = live.snapshot();
    assert_eq!(after_logout.model.model, "deepseek-v4-pro");
    assert_eq!(after_logout.model.reasoning, abycore::ReasoningEffort::Low);
}

/// Resuming a session saved on a different model/effort and then running
/// `/effort low` alone keeps the resumed session's model instead of resetting
/// to the driver's startup default; unknown effort spellings are rejected and
/// re-bind the live values.
#[test]
fn effort_switch_in_resumed_session_keeps_the_resumed_model_and_rejects_bad_effort() {
    let server = MockServer::start(vec![]);
    let live = Live::start_with_setup(&server, |workspace| {
        let store = SessionStore::new(workspace).unwrap();
        let mut snapshot = SessionSnapshot::new(
            "system",
            abycore::ModelOptions {
                model: "deepseek-v4-pro".into(),
                reasoning: abycore::ReasoningEffort::Max,
                ..abycore::ModelOptions::default()
            },
        );
        snapshot.items.push(abycore::Item::user("earlier"));
        snapshot.items.push(abycore::Item::Reasoning {
            id: None,
            content: vec![abycore::ContentPart::ReasoningText {
                text: "pro thought".into(),
            }],
            signature: Some(abycore::ThinkingSignature {
                model: "deepseek-v4-pro".into(),
                value: "sig-pro".into(),
            }),
        });
        snapshot.items.push(abycore::Item::Message {
            id: None,
            role: abycore::MessageRole::Assistant,
            content: vec![abycore::ContentPart::OutputText {
                text: "reply".into(),
            }],
            source: None,
        });
        let mut writer = store.create_new("resumed-pro", &snapshot).unwrap();
        store.append_checkpoint(&mut writer, 0, &snapshot).unwrap();
    });

    // Driver booted with `deepseek-flash` / `off`, now resume `resumed-pro`.
    live.send(Cmd::Resume {
        session_id: "resumed-pro".into(),
    });
    let resumed = live.wait(|e| {
        matches!(e, Event::Ctl(CtlEvent::SessionBound { session_id, .. }) if session_id == "resumed-pro")
    });
    assert!(matches!(
        resumed,
        Event::Ctl(CtlEvent::SessionBound {
            model: Some(ref m),
            effort: Some(ref e),
            ..
        }) if m == "deepseek-v4-pro" && e == "max"
    ));

    // Changing only effort must keep `deepseek-v4-pro` and its thinking signature.
    live.send(Cmd::SetModel {
        model: None,
        effort: Some("low".into()),
    });
    live.done("model → deepseek-v4-pro · effort low");
    let bound = live.wait(|e| matches!(e, Event::Ctl(CtlEvent::SessionBound { .. })));
    assert!(matches!(
        bound,
        Event::Ctl(CtlEvent::SessionBound {
            model: Some(ref m),
            effort: Some(ref e),
            ..
        }) if m == "deepseek-v4-pro" && e == "low"
    ));
    let saved = SessionStore::new(&live.workspace)
        .unwrap()
        .load("resumed-pro")
        .unwrap()
        .1;
    assert_eq!(saved.model.model, "deepseek-v4-pro");
    assert_eq!(saved.model.reasoning, abycore::ReasoningEffort::Low);
    assert!(
        matches!(
            &saved.items[1],
            abycore::Item::Reasoning { signature: Some(sig), .. } if sig.value == "sig-pro"
        ),
        "effort-only switch did not overwrite model or drop same-model signature"
    );

    // Unknown effort spelling fails and re-asserts the live binding.
    live.send(Cmd::SetModel {
        model: None,
        effort: Some("medium".into()),
    });
    live.wait(|e| {
        matches!(e, Event::Ctl(CtlEvent::TuiOpFailed(msg)) if msg.contains("unknown reasoning effort"))
    });
    let rebound = live.wait(|e| matches!(e, Event::Ctl(CtlEvent::SessionBound { .. })));
    assert!(matches!(
        rebound,
        Event::Ctl(CtlEvent::SessionBound {
            model: Some(ref m),
            effort: Some(ref e),
            ..
        }) if m == "deepseek-v4-pro" && e == "low"
    ));
}
