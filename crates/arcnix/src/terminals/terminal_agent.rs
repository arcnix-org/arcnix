//! The assistant's investigation mode: a question about the connected
//! server is answered by an agent that calls read-only tools through the
//! server worker. Every call and its result is shown. The agent's only way
//! to change anything is a proposed task, which opens the usual task dialog
//! for the person to review and start.
use arcnix_core::automation::ai::Message;
use arcnix_core::automation::ai_agent::{self, Proposal, Step, Tool};
use arcnix_core::automation::operations::Snippet;
use arcnix_core::automation::scripts::Template;

use crate::i18n::desktop as i18n;
use crate::server_apps_worker::{Action as AppAction, Reply};
use crate::{assistant_ui, *};

#[derive(Clone, PartialEq)]
enum Entry {
    Call {
        label: String,
        note: String,
        /// `None` while it runs.
        result: Option<std::result::Result<String, String>>,
    },
    Proposal(Proposal),
    Answer(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    /// Asking the server which system it runs.
    System(u64),
    Model(u64),
    Tool(u64),
}

#[derive(Clone, Default)]
pub(crate) struct Agent {
    investigation: ai_agent::Investigation,
    transcript: Vec<Message>,
    entries: Vec<Entry>,
    calls: usize,
    /// Whether the model was told it has no calls left.
    final_asked: bool,
    /// Whether a task was proposed; only one is shown.
    proposed: bool,
    /// The tool being run, with its serial.
    tool: Option<Tool>,
    pending: Option<Pending>,
    error: String,
    /// The server the conversation is about, and the system it runs.
    server: Option<String>,
    system: String,
}

// Switching desktops stops investigation, so only one model step can be
// active. Allow one successor while the cancelled request unwinds.
type ModelJob = Box<dyn FnOnce() + Send>;

fn model_worker() -> &'static std::sync::mpsc::SyncSender<ModelJob> {
    static JOBS: std::sync::OnceLock<std::sync::mpsc::SyncSender<ModelJob>> =
        std::sync::OnceLock::new();
    JOBS.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<ModelJob>(1);
        std::thread::spawn(move || {
            for job in rx {
                job();
            }
        });
        tx
    })
}

fn agent(s: &State) -> &Agent {
    &s.terminal.agent
}

fn agent_mut(s: &mut State) -> &mut Agent {
    &mut s.terminal.agent
}

/// Whether the agent is waiting for the provider or a tool.
pub(crate) fn busy(s: &State) -> bool {
    agent(s).pending.is_some()
}

/// Whether there is a conversation to show.
pub(crate) fn active(s: &State) -> bool {
    let agent = agent(s);
    !agent.entries.is_empty() || agent.pending.is_some() || !agent.error.is_empty()
}

/// Investigating needs a connected server: its tools read it over SSH.
pub(crate) fn available(s: &State) -> bool {
    s.local_desktop.is_none() && s.connected && s.selected.is_some()
}

/// Whether the server the conversation is about is still the connected one.
fn same_server(s: &State) -> bool {
    available(s) && s.selected == agent(s).server
}

/// Stop and forget the conversation; a reply still on its way is dropped.
pub(crate) fn reset(s: &mut State) {
    agent(s).investigation.cancel();
    *agent_mut(s) = Agent::default();
}

/// Stop waiting but keep what was found so far.
pub(crate) fn stop(s: &mut State) {
    if agent(s).pending.is_some() {
        halt(agent_mut(s), "Stopped.");
    }
}

/// End the conversation with `error`, shown on the step still reading if
/// there is one.
fn halt(agent: &mut Agent, error: &str) {
    agent.investigation.cancel();
    agent.pending = None;
    agent.tool = None;
    match agent.entries.last_mut() {
        Some(Entry::Call { result, .. }) if result.is_none() => {
            *result = Some(Err(error.to_owned()));
        }
        _ => agent.error = error.to_owned(),
    }
}

enum Next {
    Nothing,
    Think,
    Run(Tool),
}

impl Ui {
    /// Answer the bar's request as a question about the connected server.
    pub(crate) fn start_investigation(&self) {
        let question = self
            .state
            .with(|s| s.terminal.assistant.request.trim().to_owned());
        if question.is_empty()
            || !self.state.with(|s| {
                available(s)
                    && assistant_ui::configured(s)
                    && !busy(s)
                    && !terminal_assistant::busy(s)
            })
        {
            return;
        }
        self.state.revise(|s| {
            terminal_assistant::clear(s);
            let server = s.selected.clone();
            *agent_mut(s) = Agent {
                transcript: vec![Message::user(question)],
                server,
                ..Agent::default()
            };
        });
        // The prompt describes the server's own system and its tools.
        let ticket = self.state.with(|s| agent(s).investigation.ticket());
        let serial = self.send(Action::ServerApps(AppAction::AgentSystem(ticket)));
        self.state
            .revise(|s| agent_mut(s).pending = Some(Pending::System(serial)));
    }

    pub(crate) fn agent_think(&self) {
        let (settings, transcript, system, language, ticket) = self.state.with(|s| {
            (
                assistant_ui::Shown::of(&self.store, s),
                agent(s).transcript.clone(),
                agent(s).system.clone(),
                assistant_ui::reply_language(s).to_owned(),
                agent(s).investigation.ticket(),
            )
        });
        let serial = assistant_ui::next_serial();
        self.state
            .revise(|s| agent_mut(s).pending = Some(Pending::Model(serial)));
        let (tx, rx) = async_channel::bounded(1);
        let job = Box::new(move || {
            let result = ticket
                .check()
                .and_then(|()| {
                    assistant_ui::with_connection(&settings, |connection| {
                        ai_agent::next_step(connection, &transcript, &system, &language, &ticket)
                    })
                })
                .map_err(|e| (assistant_ui::refused_as_stale(&e), format!("{e:#}")));
            let _ = tx.send_blocking(result);
        });
        if model_worker().try_send(job).is_err() {
            self.agent_reply(serial, Err("The assistant is busy. Try again.".into()));
            return;
        }
        let ui = self.clone();
        if self
            .scope
            .spawn(async move {
                let result = rx
                    .recv()
                    .await
                    .unwrap_or_else(|_| Err((false, "Stopped.".into())))
                    .map_err(|(stale, error)| {
                        if stale {
                            ui.reload_ai_settings();
                        }
                        error
                    });
                ui.agent_reply(serial, result);
            })
            .is_err()
        {
            self.state.revise(|s| halt(agent_mut(s), "Stopped."));
        }
    }

    fn agent_reply(&self, serial: u64, result: std::result::Result<(String, Step), String>) {
        let next = self.state.revise(|s| {
            let agent = agent_mut(s);
            if agent.pending != Some(Pending::Model(serial)) {
                return Next::Nothing;
            }
            agent.pending = None;
            let (reply, step) = match result {
                Ok(reply) => reply,
                Err(error) => {
                    agent.error = error;
                    return Next::Nothing;
                }
            };
            agent.transcript.push(Message {
                role: arcnix_core::automation::ai::Role::Assistant,
                text: reply,
            });
            const UNFINISHED: &str =
                "The assistant didn't finish within its tool calls; ask a narrower question.";
            // Proposals and invalid replies count too, so nothing loops.
            if agent.calls >= ai_agent::MAX_CALLS + 2 && !matches!(step, Step::Answer(_)) {
                agent.error = UNFINISHED.into();
                return Next::Nothing;
            }
            let spent = agent.calls >= ai_agent::MAX_CALLS;
            match step {
                Step::Answer(answer) => {
                    agent.entries.push(Entry::Answer(answer));
                    Next::Nothing
                }
                Step::Invalid(reason) => {
                    agent.calls += 1;
                    agent.transcript.push(ai_agent::invalid_message(&reason));
                    Next::Think
                }
                Step::Call {
                    tool: Tool::ProposeTask(proposal),
                    ..
                } => {
                    agent.calls += 1;
                    // Only the first proposal is shown, even after the last call.
                    if agent.proposed {
                        agent.transcript.push(ai_agent::proposed_already_message());
                    } else {
                        agent.proposed = true;
                        agent.entries.push(Entry::Proposal(proposal));
                        agent.transcript.push(ai_agent::proposed_message());
                    }
                    Next::Think
                }
                Step::Call { .. } if spent => {
                    if agent.final_asked {
                        agent.error = UNFINISHED.into();
                        return Next::Nothing;
                    }
                    agent.final_asked = true;
                    agent.transcript.push(ai_agent::last_call_message());
                    Next::Think
                }
                Step::Call { note, tool } => {
                    agent.calls += 1;
                    agent.entries.push(Entry::Call {
                        label: tool.label(),
                        note,
                        result: None,
                    });
                    Next::Run(tool)
                }
            }
        });
        match next {
            Next::Nothing => {}
            Next::Think => self.agent_think(),
            Next::Run(tool) => self.agent_run(tool),
        }
    }

    fn agent_run(&self, tool: Tool) {
        // The conversation is about one server; stop if another is connected.
        if !self.state.with(same_server) {
            self.state.revise(|s| {
                let error = if s.connected {
                    "The server changed; ask again."
                } else {
                    "The connection was lost; ask again."
                };
                halt(agent_mut(s), error);
            });
            return;
        }
        let ticket = self.state.with(|s| agent(s).investigation.ticket());
        let serial = self.send(Action::ServerApps(AppAction::AgentTool(
            tool.clone(),
            ticket,
        )));
        self.state.revise(|s| {
            let agent = agent_mut(s);
            agent.pending = Some(Pending::Tool(serial));
            agent.tool = Some(tool);
        });
    }

    fn review_proposal(&self, proposal: &Proposal) {
        // A proposal was written for one server; never review it for another.
        if !self.state.with(same_server) {
            return;
        }
        self.choose_server_script(Template::custom(Snippet {
            parameters: vec![],
            id: new_id(),
            name: proposal.name.clone(),
            description: proposal.reason.clone(),
            command: proposal.script.clone(),
            administrator: proposal.administrator,
        }));
    }
}

/// A tool result for the agent, or the reply back when it isn't one.
pub(crate) fn apply(
    session: &mut SessionMut<'_>,
    target: &session_routing::Target,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> std::result::Result<bool, Box<std::result::Result<Reply, String>>> {
    let pending = session.terminal.agent.pending;
    let can_continue = *target == session_routing::Target::Active
        && session.local_desktop.is_none()
        && *session.connected
        && session.selected.is_some()
        && *session.selected == session.terminal.agent.server;
    let stopped = if *session.connected {
        "The server changed; ask again."
    } else {
        "The connection was lost; ask again."
    };
    if pending == Some(Pending::System(serial)) {
        let agent = &mut session.terminal.agent;
        return match result {
            Ok(Reply::AgentSystem(os)) => {
                if can_continue {
                    agent.system = ai_agent::system_name(os).to_owned();
                    Ok(true)
                } else {
                    halt(agent, stopped);
                    Ok(false)
                }
            }
            Ok(_) => {
                halt(agent, "Invalid tool response");
                Ok(false)
            }
            Err(error) => {
                halt(agent, &error);
                Ok(false)
            }
        };
    }
    if pending != Some(Pending::Tool(serial)) {
        // A result for a conversation that was closed or replaced.
        return match result {
            Ok(Reply::AgentTool(_) | Reply::AgentSystem(_) | Reply::AgentStopped) => Ok(false),
            other => Err(Box::new(other)),
        };
    }
    let agent = &mut session.terminal.agent;
    agent.pending = None;
    let output = match result {
        Ok(Reply::AgentTool(output)) => Ok(output),
        Ok(_) => Err("Invalid tool response".to_owned()),
        Err(error) => Err(error),
    };
    if let Some(tool) = agent.tool.take() {
        agent
            .transcript
            .push(ai_agent::result_message(&tool, &output));
    }
    if let Some(Entry::Call { result, .. }) = agent.entries.last_mut() {
        *result = Some(output.map(|text| {
            arcnix_core::automation::ai::clip(&text, ai_agent::RESULT_LIMIT).to_owned()
        }));
    }
    // A result that arrives after the server changed or while parked needs no
    // model follow-up. (A lost connection resets the terminal and conversation.)
    if !can_continue {
        agent.error = stopped.into();
        return Ok(false);
    }
    Ok(true)
}

/// One entry's fields, read from the state so a call's result appears.
#[derive(Clone, Copy)]
struct Entries {
    state: Cage<State>,
    index: usize,
}

impl Entries {
    fn map<T: 'static>(self, f: impl Fn(&Entry) -> T + 'static) -> glory::Bond<T> {
        let Self { state, index } = self;
        state.map(move |s| {
            let empty = Entry::Answer(String::new());
            f(agent(s).entries.get(index).unwrap_or(&empty))
        })
    }
}

fn entry_widget(ui: Ui, index: usize) -> impl Widget {
    let review = ui.clone();
    let state = ui.state;
    let entry = Entries { state, index };
    col().class("terminal-agent-entry").fill((
        when(entry.map(|e| matches!(e, Entry::Call { .. })), move || {
            col().class("terminal-agent-call").fill((
                text()
                    .class("terminal-agent-label")
                    .content(i18n::bind(entry.map(|e| match e {
                        Entry::Call { label, .. } => label.clone(),
                        _ => String::new(),
                    }))),
                text().class("subtle").content(entry.map(|e| match e {
                    Entry::Call { note, .. } => note.clone(),
                    _ => String::new(),
                })),
                // Server output is shown as it is; only errors are translated.
                text()
                    .class("terminal-agent-result")
                    .selectable(true)
                    .content(entry.map(|e| match e {
                        Entry::Call {
                            result: Some(Ok(text)),
                            ..
                        } => text.clone(),
                        _ => String::new(),
                    })),
                text()
                    .class("terminal-agent-status")
                    .content(i18n::bind(entry.map(|e| match e {
                        Entry::Call { result: None, .. } => "Reading…".to_owned(),
                        Entry::Call {
                            result: Some(Ok(text)),
                            ..
                        } if text.trim().is_empty() => "No output.".to_owned(),
                        _ => String::new(),
                    }))),
                text()
                    .class("software-error terminal-agent-status")
                    .selectable(true)
                    .content(i18n::bind(entry.map(|e| match e {
                        Entry::Call {
                            result: Some(Err(error)),
                            ..
                        } => error.clone(),
                        _ => String::new(),
                    }))),
            ))
        }),
        when(entry.map(|e| matches!(e, Entry::Proposal(_))), move || {
            let review = review.clone();
            let proposal = move || match state.with(|s| agent(s).entries.get(index).cloned()) {
                Some(Entry::Proposal(proposal)) => Some(proposal),
                _ => None,
            };
            col().class("terminal-agent-proposal").fill((
                row().class("terminal-agent-proposal-title").fill((
                    text()
                        .class("terminal-agent-label")
                        .content(entry.map(|e| match e {
                            Entry::Proposal(p) => p.name.clone(),
                            _ => String::new(),
                        })),
                    when(
                        entry.map(|e| matches!(e, Entry::Proposal(p) if p.administrator)),
                        || {
                            text()
                                .class("terminal-agent-badge")
                                .content(i18n::bind("As administrator"))
                        },
                    ),
                )),
                text().class("subtle").content(entry.map(|e| match e {
                    Entry::Proposal(p) => p.reason.clone(),
                    _ => String::new(),
                })),
                text()
                    .class("terminal-assistant-command")
                    .selectable(true)
                    .content(entry.map(|e| match e {
                        Entry::Proposal(p) => p.script.clone(),
                        _ => String::new(),
                    })),
                row().class("terminal-assistant-actions").fill((
                    sapid::button()
                        .class("button primary")
                        .label(i18n::bind("Review task…"))
                        .enabled(state.map(same_server))
                        .on_press(move || {
                            if let Some(proposal) = proposal() {
                                review.review_proposal(&proposal);
                            }
                        }),
                    text().class("subtle").content(i18n::bind(state.map(|s| {
                        if same_server(s) {
                            "Nothing runs until you start it in the task dialog."
                        } else {
                            "This task was proposed for another server."
                        }
                        .to_owned()
                    }))),
                )),
            ))
        }),
        when(entry.map(|e| matches!(e, Entry::Answer(_))), move || {
            text()
                .class("terminal-assistant-explanation terminal-agent-answer")
                .selectable(true)
                .content(entry.map(|e| match e {
                    Entry::Answer(answer) => answer.clone(),
                    _ => String::new(),
                }))
        }),
    ))
}

pub(crate) fn conversation(ui: Ui) -> impl Widget {
    let state = ui.state;
    col().class("terminal-agent").fill((
        each(
            state
                .map(|s| (0..agent(s).entries.len()).collect::<Vec<_>>())
                .with_partial_eq(),
        )
        .key(|index| *index)
        .children(move |item| entry_widget(ui.clone(), item.value.get())),
        when(state.map(busy), || {
            text()
                .class("subtle terminal-assistant-busy")
                .content(i18n::bind("Investigating…"))
        }),
        when(state.map(|s| !agent(s).error.is_empty()), move || {
            text()
                .class("software-error terminal-assistant-error")
                .selectable(true)
                .content(i18n::bind(state.map(|s| agent(s).error.clone())))
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_invalidates_the_current_investigation() {
        let mut agent = Agent {
            pending: Some(Pending::Model(42)),
            ..Agent::default()
        };
        let ticket = agent.investigation.ticket();
        halt(&mut agent, "Stopped.");
        assert!(ticket.cancelled());
        assert!(agent.pending.is_none());
    }

    #[test]
    fn model_worker_bounds_outstanding_steps() {
        use std::sync::mpsc::{TrySendError, channel};
        use std::time::Duration;

        let (started, active) = channel();
        let (release, wait) = channel();
        let worker = model_worker();
        worker
            .try_send(Box::new(move || {
                let _ = started.send(());
                let _ = wait.recv();
            }))
            .unwrap();
        active.recv_timeout(Duration::from_secs(5)).unwrap();
        let (done, finished) = channel();
        worker
            .try_send(Box::new(move || {
                let _ = done.send(());
            }))
            .unwrap();
        assert!(matches!(
            worker.try_send(Box::new(|| {})),
            Err(TrySendError::Full(_))
        ));
        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn system_reply_cannot_start_model_for_a_different_server() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        state.selected = Some("B".into());
        state.connected = true;
        state.terminal.agent.server = Some("A".into());
        state.terminal.agent.pending = Some(Pending::System(42));
        assert!(matches!(
            state.apply_session_server_app_reply(
                &session_routing::Target::Active,
                &Some("B".into()),
                42,
                Ok(Reply::AgentSystem(
                    arcnix_core::connection::host::HostOs::Linux
                )),
                &store,
            ),
            Ok(server_apps_ui::SessionFollowUp::None)
        ));
        assert!(state.terminal.agent.pending.is_none());
        assert!(state.terminal.agent.system.is_empty());
    }

    #[test]
    fn parked_agent_replies_and_duplicate_errors_only_affect_owner() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("A".to_owned());
        state.selected = Some("B".into());
        state.connected = true;
        state.terminal.agent.server = Some("B".into());
        state.terminal.agent.pending = Some(Pending::Tool(99));

        let mut parked = ServerSession::new(String::new());
        parked.selected = key.clone();
        parked.connected = true;
        parked.terminal.agent.server = key.clone();
        parked.terminal.agent.pending = Some(Pending::Tool(10));
        parked.terminal.agent.entries.push(Entry::Call {
            label: "Disk".into(),
            note: String::new(),
            result: None,
        });
        state.parked.insert(key.clone(), parked);

        // Stale serial error does not match either session.
        assert!(
            state
                .apply_session_server_app_reply(
                    &session_routing::Target::Parked,
                    &key,
                    9,
                    Err("stale".into()),
                    &store,
                )
                .is_err()
        );
        assert_eq!(
            state.parked[&key].terminal.agent.pending,
            Some(Pending::Tool(10))
        );
        assert!(state.parked[&key].terminal.agent.error.is_empty());

        // Matching tool error settles only the parked owner and never triggers foreground think.
        assert!(matches!(
            state.apply_session_server_app_reply(
                &session_routing::Target::Parked,
                &key,
                10,
                Err("tool failed".into()),
                &store,
            ),
            Ok(server_apps_ui::SessionFollowUp::None)
        ));
        let owner = &state.parked[&key].terminal.agent;
        assert!(owner.pending.is_none());
        assert_eq!(owner.error, "The server changed; ask again.");
        assert!(matches!(
            owner.entries.last(),
            Some(Entry::Call {
                result: Some(Err(msg)),
                ..
            }) if msg == "tool failed"
        ));

        // Duplicate typed reply is dropped without touching owner or foreground.
        assert!(matches!(
            state.apply_session_server_app_reply(
                &session_routing::Target::Parked,
                &key,
                10,
                Ok(Reply::AgentTool("late".into())),
                &store,
            ),
            Ok(server_apps_ui::SessionFollowUp::None)
        ));
        assert_eq!(state.terminal.agent.pending, Some(Pending::Tool(99)));
        assert!(state.terminal.agent.error.is_empty());
    }
}
