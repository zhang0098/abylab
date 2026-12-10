//! `abylab ask "<question>"`: one question, one answer, then exit.
//!
//! The same driver the TUI runs, without a screen: one prompt goes in, the
//! answer comes out on stdout, the process exits. Reasoning, tool cards and
//! progress never reach stdout — only the answer does — and problems go to
//! stderr with a non-zero exit code, so `abylab ask … > answer.md` is safe to
//! script.
//!
//! Nobody is at the keyboard, so the two things a UI answers by hand are
//! settled here instead: a permission ask follows the launch preset's own
//! sandbox (`allow` — the preset still decides what a tool may touch), and a
//! model question is declined, leaving the agent to pick its own reading and
//! say so rather than inventing a choice the user never made.

use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

use abylab_backend::{Cmd, CtlEvent, Event, PermissionReply, TurnStatus, UiEvent};

use crate::locale::{Locale, UiSettings};
use crate::program_status::{ProgramState, StatusEmitter, StatusReport};
use crate::runtime::RuntimeConfig;

/// How long a wait with nothing to do lasts before the driver is checked
/// again. The turn's outcome never depends on it.
const POLL: Duration = Duration::from_millis(100);

/// The option id the driver's permission ask names for "yes".
const ALLOW: &str = "allow";

/// Ask once, headless, and print the answer. `Ok` is a turn that finished; a
/// failure — including a turn the driver reported as failed — is an `Err`, so
/// the shell sees a non-zero exit code.
pub fn run(
    cfg: &RuntimeConfig,
    session_id: &str,
    question: &str,
    limits: abylab_backend::TurnLimits,
    compaction: Option<abylab_backend::CompactionConfig>,
) -> anyhow::Result<()> {
    let locale = UiSettings::load(&cfg.home).language;
    let mut emitter = StatusEmitter::for_stderr();
    let mut stderr = io::stderr();

    // Refused here, before a session is opened: the driver says the same thing,
    // but its line arrives as a failed turn, and the fix is a login rather than
    // a retry — the two ways to supply a key belong in the first line the
    // caller sees.
    if !cfg.has_credentials() {
        let _ = emitter.emit_root(
            StatusReport::root(ProgramState::Error)
                .with_msg(locale.tr("No API key configured", "未配置 API Key")),
            &mut stderr,
        );
        anyhow::bail!(
            "no API key — run abylab once and /login <apikey>, or pass --api-key <key> \
             for this run (get a key at https://platform.deepseek.com/)"
        );
    }
    let _ = emitter.emit_root(
        StatusReport::root(ProgramState::Working).with_msg(question),
        &mut stderr,
    );
    let (tx, rx) = mpsc::channel::<Event>();
    let handle = abylab_backend::driver::spawn(
        crate::controller::driver_config(cfg, session_id, limits, compaction),
        move |event| {
            // The driver's thread must never block on the sink; a closed
            // receiver simply drops the event.
            let _ = tx.send(event);
        },
    )
    .map_err(|err| {
        let _ = emitter.emit_root(
            StatusReport::root(ProgramState::Error).with_msg(&err),
            &mut stderr,
        );
        anyhow::Error::msg(err)
    })?;
    handle.send(Cmd::PromptForSession {
        session_id: session_id.to_string(),
        text: question.to_string(),
    });

    let mut turn = Turn::new_with_context(session_id, locale, question);
    let ending = turn.wait_with_status(&rx, &mut emitter, &mut stderr);
    // Stop the turn (there is none left to stop, but the driver's own loop is
    // still holding the session writer) before the answer goes out.
    handle.shutdown();
    turn.emit_ending(ending, &mut emitter, &mut stderr);
    finish(&turn, ending)
}

/// One headless turn: the answer it streamed and, when the driver named one,
/// the reason it stopped.
struct Turn {
    /// The answer, as streamed: the last assistant message's text.
    answer: String,
    session: String,
    turn_id: Option<u64>,
    /// A step's stream finished (or nothing has streamed yet), so the next
    /// delta starts a new message and replaces what is buffered.
    at_message_start: bool,
    /// The driver's own words for a failure, when it had any.
    failure: Option<String>,
    locale: Locale,
    question: String,
    active_tool: Option<String>,
    plan_progress: Option<u8>,
    plan_active: Option<String>,
}

impl Turn {
    #[cfg(test)]
    fn new(session: &str) -> Self {
        Self::new_with_context(session, Locale::En, "")
    }

    fn new_with_context(session: &str, locale: Locale, question: &str) -> Self {
        Self {
            answer: String::new(),
            session: session.into(),
            turn_id: None,
            at_message_start: true,
            failure: None,
            locale,
            question: question.into(),
            active_tool: None,
            plan_progress: None,
            plan_active: None,
        }
    }

    /// Wait for the turn to end, serving what nobody is here to serve.
    #[cfg(test)]
    fn wait(&mut self, rx: &Receiver<Event>) -> Ending {
        let mut emitter = StatusEmitter::new(false, false);
        let mut sink = io::sink();
        self.wait_with_status(rx, &mut emitter, &mut sink)
    }

    fn wait_with_status(
        &mut self,
        rx: &Receiver<Event>,
        emitter: &mut StatusEmitter,
        out: &mut impl Write,
    ) -> Ending {
        loop {
            match rx.recv_timeout(POLL) {
                Ok(event) => {
                    if let Some(ending) = self.observe(event) {
                        break ending;
                    }
                    let _ = emitter.emit_root(self.working_report(), out);
                }
                Err(RecvTimeoutError::Timeout) => continue,
                // The driver's thread is gone: no answer is coming, and the
                // reason is already in whatever it reported before leaving.
                Err(RecvTimeoutError::Disconnected) => {
                    self.failure
                        .get_or_insert_with(|| "the driver stopped".into());
                    break Ending::Failed;
                }
            }
        }
    }

    fn working_report(&self) -> StatusReport {
        let msg = self
            .active_tool
            .clone()
            .or_else(|| self.plan_active.clone())
            .or_else(|| (!self.question.trim().is_empty()).then(|| self.question.clone()))
            .unwrap_or_else(|| self.locale.tr("Working", "处理中").into());
        StatusReport::root(ProgramState::Working)
            .with_progress(self.plan_progress)
            .with_msg(msg)
    }

    fn emit_ending(&self, ending: Ending, emitter: &mut StatusEmitter, out: &mut impl Write) {
        let report = match ending {
            Ending::Answered => StatusReport::root(ProgramState::Done)
                .with_msg(self.locale.tr("Completed", "已完成")),
            Ending::Interrupted => StatusReport::root(ProgramState::Idle),
            Ending::Truncated => StatusReport::root(ProgramState::Error).with_msg(
                self.locale
                    .tr("Reached output token limit", "输出达到长度上限"),
            ),
            Ending::Failed => StatusReport::root(ProgramState::Error).with_msg(
                self.failure
                    .as_deref()
                    .unwrap_or(self.locale.tr("Turn failed", "回合失败")),
            ),
        };
        let _ = emitter.emit_root(report, out);
    }

    /// One driver event; `Some(ending)` once the turn is over.
    fn observe(&mut self, event: Event) -> Option<Ending> {
        if let Event::Ui(ui) = &event {
            if ui.session().is_some_and(|session| session != self.session) {
                return None;
            }
            if let UiEvent::TurnEnd { turn, .. } = ui {
                if self.turn_id.is_some_and(|expected| expected != *turn) {
                    return None;
                }
            }
        }
        match event {
            Event::Ui(UiEvent::TurnStart { turn, .. }) => {
                self.turn_id = Some(turn);
                None
            }
            // A UI keeps every message it ever printed. One `ask` keeps the
            // answer, so text that follows a finished step replaces the message
            // before it: a preamble before a tool call gives way to the answer.
            Event::Ui(UiEvent::TextDelta { text, .. }) => {
                if self.at_message_start {
                    self.answer.clear();
                    self.at_message_start = false;
                }
                self.answer.push_str(&text);
                None
            }
            Event::Ui(UiEvent::ToolCall {
                name, arguments, ..
            }) => {
                let title = crate::transcript::tool_title(&name, &arguments);
                self.active_tool = Some(if title.trim().is_empty() {
                    name
                } else {
                    format!("{name} · {}", title.trim())
                });
                None
            }
            Event::Ui(UiEvent::ToolStarted { name, .. }) => {
                if self.active_tool.is_none() {
                    self.active_tool = Some(name);
                }
                None
            }
            Event::Ui(UiEvent::ToolResult { .. }) => {
                self.active_tool = None;
                None
            }
            Event::Ui(UiEvent::Plan {
                completed,
                total,
                active,
                summary,
                ..
            }) => {
                if summary.is_empty() || total == 0 {
                    self.plan_progress = None;
                    self.plan_active = None;
                } else {
                    self.plan_progress =
                        Some(((completed.saturating_mul(100)) / total).min(100) as u8);
                    self.plan_active = active
                        .filter(|s| !s.trim().is_empty())
                        .map(|task| format!("{completed}/{total} · {}", task.trim()));
                }
                None
            }
            // Every step's stream ends here — a tool-only step says nothing,
            // and must not throw the answer away.
            Event::Ui(UiEvent::AssistantFinal { .. }) => {
                self.at_message_start = true;
                None
            }
            Event::Ui(UiEvent::TurnEnd { kind, error, .. }) => {
                self.failure = error;
                Some(Ending::of(kind))
            }
            Event::Ctl(CtlEvent::Interrupted) => Some(Ending::Interrupted),
            // A failure ends the run: there is nobody to retry for, and a
            // non-zero exit code is what the caller is entitled to.
            Event::Ctl(CtlEvent::Error(text)) => {
                self.failure = Some(text);
                Some(Ending::Failed)
            }
            Event::Ctl(CtlEvent::Warning(note)) => {
                eprintln!("abylab ask: {note}");
                None
            }
            // Allow once, by the id the driver's own ask uses. An ask with no
            // way to say yes is cancelled, and the tool call comes back to the
            // agent as denied.
            Event::PermissionAsk { options, reply, .. } => {
                let allow = options
                    .iter()
                    .find(|option| option.kind == "allow_once" || option.option_id == ALLOW);
                let _ = reply.send(match allow {
                    Some(option) => PermissionReply::Selected(option.option_id.clone()),
                    None => PermissionReply::Cancelled,
                });
                None
            }
            // Declining a question is not failing one: the tool reports the
            // cancellation and the agent carries on without the answer.
            Event::UserQuestion { reply, .. } => {
                let _ = reply.send(None);
                None
            }
            _ => None,
        }
    }
}

/// How a turn ended, as the exit code sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
    /// The turn ran to the agent's own stop, answer included.
    Answered,
    /// The answer stopped at the output limit: it goes out, the exit code says
    /// it is not the whole one.
    Truncated,
    /// The turn was cancelled.
    Interrupted,
    /// The turn did not finish; `Turn::failure` names why when the driver did.
    Failed,
}

impl Ending {
    fn of(kind: TurnStatus) -> Ending {
        match kind {
            TurnStatus::Completed => Ending::Answered,
            TurnStatus::Incomplete => Ending::Truncated,
            TurnStatus::Interrupted => Ending::Interrupted,
            // "failed", "error", and anything a later driver adds: not a
            // finished answer until it says so.
            _ => Ending::Failed,
        }
    }
}

/// Print what the turn produced and turn its ending into an exit code.
fn finish(turn: &Turn, ending: Ending) -> anyhow::Result<()> {
    let answer = turn.answer.trim_end();
    if matches!(ending, Ending::Answered | Ending::Truncated) && !answer.is_empty() {
        println!("{answer}");
    }
    match ending {
        Ending::Answered => Ok(()),
        Ending::Truncated => anyhow::bail!(
            "the answer reached its output limit (max_tokens) and was cut off mid-thought"
        ),
        Ending::Interrupted => anyhow::bail!("the turn was interrupted"),
        Ending::Failed => match &turn.failure {
            Some(reason) => anyhow::bail!("{reason}"),
            None => anyhow::bail!("the turn failed"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use abylab_backend::{AskOption, UserQuestion, UserQuestionOption};

    fn delta(session: &str, text: &str) -> Event {
        Event::Ui(UiEvent::TextDelta {
            session: session.into(),
            text: text.into(),
        })
    }

    /// A step - one model request - finished streaming.
    fn step_done(session: &str) -> Event {
        Event::Ui(UiEvent::AssistantFinal {
            session: session.into(),
            text: String::new(),
            model: None,
        })
    }

    fn turn_end(session: &str, kind: TurnStatus) -> Event {
        Event::Ui(UiEvent::TurnEnd {
            session: session.into(),
            kind,
            turn: 1,
            error: None,
            usage: Default::default(),
        })
    }

    /// Only the last message is the answer: a preamble before a tool call is
    /// not what the question asked for, and a tool-only step says nothing, so
    /// it must not throw away what the message before it said.
    #[test]
    fn the_answer_is_the_last_message_the_turn_spoke() {
        let mut turn = Turn::new("s");
        for event in [
            delta("s", "let me "),
            delta("s", "look"),
            step_done("s"),
            // A tool ran; the model said nothing about it.
            step_done("s"),
            delta("s", "the answer "),
            delta("s", "is 42"),
            step_done("s"),
        ] {
            assert_eq!(turn.observe(event), None, "the turn is still running");
        }
        assert_eq!(turn.answer, "the answer is 42");

        // A tool-only final step keeps the last spoken message.
        assert_eq!(turn.observe(step_done("s")), None);
        assert_eq!(turn.answer, "the answer is 42");
        assert_eq!(
            turn.observe(turn_end("s", TurnStatus::Completed)),
            Some(Ending::Answered)
        );
    }

    /// Every ending a driver can send maps to something the shell can read, and
    /// only a completed turn is a success.
    #[test]
    fn only_a_finished_turn_exits_zero() {
        for (kind, expected) in [
            (TurnStatus::Completed, Ending::Answered),
            (TurnStatus::Incomplete, Ending::Truncated),
            (TurnStatus::Interrupted, Ending::Interrupted),
            (TurnStatus::Failed, Ending::Failed),
            (TurnStatus::Error, Ending::Failed),
        ] {
            assert_eq!(Ending::of(kind), expected, "kind {kind}");
        }
        let turn = Turn::new("s");
        assert!(finish(&turn, Ending::Answered).is_ok());
        for ending in [Ending::Truncated, Ending::Interrupted, Ending::Failed] {
            assert!(
                finish(&turn, ending).is_err(),
                "{ending:?} must fail the run"
            );
        }
    }

    /// A complete turn prints its answer and nothing else; a failure names the
    /// driver's reason rather than a generic line.
    #[test]
    fn a_finished_answer_is_the_whole_of_what_goes_out() {
        let mut turn = Turn::new("s");
        turn.observe(delta("s", "42\n"));
        turn.observe(step_done("s"));
        let ending = turn
            .observe(turn_end("s", TurnStatus::Completed))
            .expect("over");
        assert!(finish(&turn, ending).is_ok());

        let mut turn = Turn::new("s");
        assert_eq!(
            turn.observe(Event::Ctl(CtlEvent::Error("no API key".into()))),
            Some(Ending::Failed),
        );
        let err = finish(&turn, Ending::Failed).expect_err("a failure is not an answer");
        assert!(err.to_string().contains("no API key"), "{err:#}");
    }

    /// Nobody is at the keyboard: a permission ask is granted by id, and a
    /// question the agent asks itself is declined instead of answered.
    #[test]
    fn the_two_asks_are_answered_without_a_keyboard() {
        let (allow_tx, mut allow_rx) = tokio::sync::oneshot::channel();
        let mut turn = Turn::new("s");
        assert_eq!(
            turn.observe(Event::PermissionAsk {
                session: "s".into(),
                title: "allow bash?".into(),
                options: vec![
                    AskOption {
                        option_id: "reject".into(),
                        kind: "reject_once".into(),
                        name: "Reject".into(),
                    },
                    AskOption {
                        option_id: "allow".into(),
                        kind: "allow_once".into(),
                        name: "Allow once".into(),
                    },
                ],
                reply: allow_tx,
            }),
            None,
            "the turn keeps running"
        );
        assert_eq!(
            allow_rx.try_recv().expect("the driver got an answer"),
            PermissionReply::Selected("allow".into()),
        );

        // An ask with no way to say yes is cancelled: the preset's sandbox
        // still bounds what the tool may do, and inventing consent is worse.
        let (deny_tx, mut deny_rx) = tokio::sync::oneshot::channel();
        turn.observe(Event::PermissionAsk {
            session: "s".into(),
            title: "allow something?".into(),
            options: vec![AskOption {
                option_id: "reject".into(),
                kind: "reject_once".into(),
                name: "Reject".into(),
            }],
            reply: deny_tx,
        });
        assert_eq!(
            deny_rx.try_recv().expect("the driver got an answer"),
            PermissionReply::Cancelled,
        );

        let (ask_tx, mut ask_rx) = tokio::sync::oneshot::channel();
        turn.observe(Event::UserQuestion {
            session: "s".into(),
            question: UserQuestion {
                id: "q1".into(),
                question: "which one?".into(),
                header: None,
                options: vec![UserQuestionOption {
                    label: "one".into(),
                    description: None,
                }],
                multi_select: false,
            },
            reply: ask_tx,
        });
        assert_eq!(
            ask_rx.try_recv().expect("the tool got an answer"),
            None,
            "a declined question is how the agent learns to decide itself",
        );
    }

    /// An advisory is worth a line, but it is not the end of the run.
    #[test]
    fn a_warning_does_not_end_the_run() {
        let mut turn = Turn::new("s");
        assert_eq!(
            turn.observe(Event::Ctl(CtlEvent::Warning("skills: broken".into()))),
            None
        );
        assert_eq!(
            turn.observe(turn_end("s", TurnStatus::Completed)),
            Some(Ending::Answered)
        );
        // Neither does the transcript furniture an answer is not made of.
        assert_eq!(
            turn.observe(Event::Ui(UiEvent::UserMessage {
                session: "s".into(),
                text: "hi".into(),
            })),
            None
        );
        assert_eq!(
            turn.observe(Event::Ui(UiEvent::Usage {
                session: "s".into(),
                input: 1,
                output: 1,
                cached: 0,
                reasoning: 0,
            })),
            None
        );
    }
    #[test]
    fn terminal_result_is_self_contained_and_ignores_other_sessions() {
        let (tx, rx) = mpsc::channel();
        tx.send(delta("child", "unrelated answer")).unwrap();
        tx.send(turn_end("child", TurnStatus::Completed)).unwrap();
        tx.send(Event::Ui(UiEvent::TurnEnd {
            session: "s".into(),
            turn: 7,
            kind: TurnStatus::Error,
            error: Some("checkpoint device unavailable".into()),
            usage: Default::default(),
        }))
        .unwrap();
        // Keep the sender alive: completion cannot depend on disconnect or a
        // trailing control event/timer, and must retain the exact failure.
        let mut turn = Turn::new("s");
        assert_eq!(turn.wait(&rx), Ending::Failed);
        assert!(turn.answer.is_empty());
        assert!(finish(&turn, Ending::Failed)
            .unwrap_err()
            .to_string()
            .contains("checkpoint device unavailable"));
        drop(tx);
    }

    #[test]
    fn headless_ask_emits_osc_7501_working_progress_and_terminal_outcomes() {
        let (tx, rx) = mpsc::channel();
        tx.send(Event::Ui(UiEvent::Plan {
            session: "s".into(),
            summary: "1/2".into(),
            todos: vec![],
            active: Some("Check logs".into()),
            active_extra: 0,
            completed: 1,
            total: 2,
        }))
        .unwrap();
        tx.send(Event::Ui(UiEvent::ToolCall {
            session: "s".into(),
            call_id: "c1".into(),
            name: "read".into(),
            arguments: r#"{"file_path":"src/main.rs"}"#.into(),
        }))
        .unwrap();
        tx.send(delta("s", "all clear")).unwrap();
        tx.send(turn_end("s", TurnStatus::Completed)).unwrap();

        let mut emitter = StatusEmitter::new(true, false);
        let mut wire = Vec::new();
        let mut turn = Turn::new_with_context("s", Locale::En, "check repo");
        let ending = turn.wait_with_status(&rx, &mut emitter, &mut wire);
        turn.emit_ending(ending, &mut emitter, &mut wire);

        let text = String::from_utf8(wire).unwrap();
        assert!(text.contains("\x1b]7501;state=working:app=abylab:progress=50:msg="));
        assert!(text.contains("\x1b]7501;state=done:app=abylab:msg="));
        assert!(!text.contains("state=clear"));
        drop(tx);
    }
}
