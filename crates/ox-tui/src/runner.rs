//! Async terminal runner driving [`App`] with Crossterm events and [`Agent`].

use std::io;

use anyhow::Result;
use crossterm::event::{Event, EventStream};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::{Stream, StreamExt as _};
use ox_core::agent::{Agent, AgentEvent, AgentEventStream};
use ox_core::message::Message;
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use tokio::sync::mpsc;

use crate::app::{App, AppAction};
use crate::statusline::{StatusLineInput, run_statusline_command};
use crate::theme::Theme;
use crate::ui::render;

/// Runs the interactive terminal UI until the user quits.
pub async fn run_tui(agent: Agent, model: impl Into<String>) -> Result<()> {
    run_tui_with_theme(agent, model, Theme::default()).await
}

/// Runs the interactive terminal UI with a custom [`Theme`] until the user quits.
pub async fn run_tui_with_theme(
    agent: Agent,
    model: impl Into<String>,
    theme: Theme,
) -> Result<()> {
    let app = App::new(model).with_theme(theme);
    run_tui_with_app(agent, app).await
}

/// Runs the interactive terminal UI with a preconfigured [`App`] until the user quits.
pub async fn run_tui_with_app(agent: Agent, mut app: App) -> Result<()> {
    let mut guard = TerminalGuard::enter()?;
    let mut events = EventStream::new();
    run_loop(guard.terminal_mut(), &mut app, &mut events, |messages| {
        agent.run(messages)
    })
    .await
}

async fn run_loop<B, S, F>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    events: &mut S,
    mut start_turn: F,
) -> Result<()>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    S: Stream<Item = io::Result<Event>> + Unpin,
    F: FnMut(Vec<Message>) -> AgentEventStream,
{
    let mut active_stream: Option<AgentEventStream> = None;
    let (statusline_tx, mut statusline_rx) = mpsc::unbounded_channel::<Option<String>>();
    let mut last_statusline_input: Option<StatusLineInput> = None;
    let mut statusline_in_flight = false;

    loop {
        if let Some(command) = app.statusline().command.clone()
            && !statusline_in_flight
        {
            let input = app.statusline_input();
            if last_statusline_input.as_ref() != Some(&input) {
                last_statusline_input = Some(input.clone());
                statusline_in_flight = true;
                let tx = statusline_tx.clone();
                tokio::task::spawn_blocking(move || {
                    let output = run_statusline_command(&command, &input).ok();
                    _ = tx.send(output);
                });
            }
        }

        terminal.draw(|frame| render(app, frame))?;
        if app.should_quit() {
            break;
        }

        tokio::select! {
            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(Event::Key(key))) => {
                        match app.handle_key(key) {
                            Some(AppAction::Submit(prompt)) => {
                                let messages = app.submit_user_message(prompt);
                                active_stream = Some(start_turn(messages));
                            }

                            Some(AppAction::ClearScreen) => {
                                terminal.clear()?;
                            }

                            Some(AppAction::Quit) => break,

                            None => {}
                        }
                    }

                    Some(Ok(_)) => {}

                    Some(Err(err)) => return Err(err.into()),

                    None => break,
                }
            }

            maybe_agent = next_agent_event(&mut active_stream), if active_stream.is_some() => {
                if let Some(event) = maybe_agent {
                    app.apply_agent_event(event);
                } else {
                    active_stream = None;
                    if app.is_busy() {
                        app.apply_agent_event(AgentEvent::Error(
                            "agent stream ended unexpectedly".into(),
                        ));
                    }
                }
            }

            Some(output) = statusline_rx.recv(), if statusline_in_flight => {
                statusline_in_flight = false;
                app.set_external_statusline(output);
            }
        }
    }

    Ok(())
}

async fn next_agent_event(stream: &mut Option<AgentEventStream>) -> Option<AgentEvent> {
    match stream {
        Some(inner) => inner.next().await,
        None => None,
    }
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen) {
            let _: io::Result<()> = disable_raw_mode();
            return Err(err.into());
        }
        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self { terminal }),

            Err(err) => {
                let _: io::Result<()> = execute!(io::stdout(), LeaveAlternateScreen);
                let _: io::Result<()> = disable_raw_mode();
                Err(err.into())
            }
        }
    }

    fn terminal_mut(&mut self) -> &mut Terminal<CrosstermBackend<io::Stdout>> {
        &mut self.terminal
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _: io::Result<()> = disable_raw_mode();
        let _: io::Result<()> = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _: io::Result<()> = self.terminal.show_cursor();
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;
    use std::sync::Arc;

    use async_trait::async_trait;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use futures_util::stream;
    use ox_core::agent::{Agent, AgentConfig};
    use ox_core::client::{
        ClientError, EventStream as WireEventStream, Request, ResponseEvent, StopReason, Usage,
        Wire,
    };
    use ox_core::tools::{ToolContext, ToolRegistry};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use tokio::sync::mpsc;

    use crate::app::{App, AppStatus, TranscriptEntry};

    use super::run_loop;

    struct StaticWire;

    #[async_trait]
    impl Wire for StaticWire {
        async fn stream(&self, _req: Request) -> Result<WireEventStream, ClientError> {
            let events = vec![
                Ok(ResponseEvent::TextDelta("pong".into())),
                Ok(ResponseEvent::Usage(Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    ..Usage::default()
                })),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ];
            Ok(Box::pin(stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn run_loop_submits_prompt_streams_response_and_quits() {
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut app = App::new("gemini-4-hydrogen");

        let agent = Agent::new(
            Arc::new(StaticWire),
            Arc::new(ToolRegistry::new()),
            ToolContext::new(PathBuf::from(".")),
            AgentConfig::new("gemini-4-hydrogen"),
        );

        let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::NONE,
        ))))
        .expect("send key");
        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))))
        .expect("send enter");

        let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

        // Spawn a task to send Ctrl+C shortly after the agent finishes
        let quit_tx = tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let _: Result<(), _> = quit_tx.send(Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))));
        });

        run_loop(&mut terminal, &mut app, &mut events, |messages| {
            agent.run(messages)
        })
        .await
        .expect("run_loop should succeed");

        assert!(app.should_quit());
        assert_eq!(app.status(), &AppStatus::Idle);
        assert_eq!(
            app.entries(),
            &[
                TranscriptEntry::User("p".into()),
                TranscriptEntry::Assistant("pong".into()),
            ]
        );
        assert_eq!(app.usage().input_tokens, 10);
        assert_eq!(app.usage().output_tokens, 5);
    }

    #[tokio::test]
    async fn run_loop_recovers_to_idle_on_unexpected_stream_close() {
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut app = App::new("gpt-6.2");

        let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
        ))))
        .expect("send key");
        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))))
        .expect("send enter");

        let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

        let quit_tx = tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let _: Result<(), _> = quit_tx.send(Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))));
        });

        run_loop(&mut terminal, &mut app, &mut events, |_| {
            Box::pin(stream::empty())
        })
        .await
        .expect("run_loop should succeed");

        assert_eq!(app.status(), &AppStatus::Idle);
        assert!(!app.is_busy());
        assert_eq!(
            app.entries(),
            &[
                TranscriptEntry::User("a".into()),
                TranscriptEntry::System("error: agent stream ended unexpectedly".into()),
            ]
        );
    }

    #[tokio::test]
    async fn run_loop_handles_non_key_eof_and_event_errors() {
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut app = App::new("claude-sonnet-5-5");

        let mut events = Box::pin(stream::iter(vec![Ok(Event::Resize(80, 12))]));
        run_loop(&mut terminal, &mut app, &mut events, |_| {
            Box::pin(stream::empty())
        })
        .await
        .expect("EOF on event stream should exit cleanly");

        let mut err_events = Box::pin(stream::iter(vec![Err(io::Error::other("tty closed"))]));
        let err = run_loop(&mut terminal, &mut app, &mut err_events, |_| {
            Box::pin(stream::empty())
        })
        .await
        .expect_err("event stream error should propagate");
        assert!(err.to_string().contains("tty closed"));
    }

    #[tokio::test]
    async fn run_loop_clears_terminal_on_ctrl_l() {
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut app = App::new("gemini-4-hydrogen");

        for i in 1..=3 {
            app.submit_user_message(format!("turn-{i}"));
            app.apply_agent_event(ox_core::agent::AgentEvent::Done {
                reason: ox_core::agent::AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: Vec::new(),
            });
        }

        let mut events = Box::pin(stream::iter(vec![
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('l'),
                KeyModifiers::CONTROL,
            ))),
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))),
        ]));

        run_loop(&mut terminal, &mut app, &mut events, |_| {
            Box::pin(stream::empty())
        })
        .await
        .expect("run_loop should handle Ctrl+L cleanly");

        assert_eq!(app.hidden_turns(), 1);
        assert!(app.should_quit());
    }

    #[tokio::test]
    async fn run_loop_updates_external_statusline_asynchronously() {
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let mut app = App::new("gemini-4-hydrogen").with_statusline(
            crate::statusline::StatusLineConfig::with_command(vec![
                "sh".into(),
                "-c".into(),
                "printf 'async-status-ok'".into(),
            ]),
        );

        let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

        let quit_tx = tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let _: Result<(), _> = quit_tx.send(Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))));
        });

        run_loop(&mut terminal, &mut app, &mut events, |_| {
            Box::pin(stream::empty())
        })
        .await
        .expect("run_loop should succeed");

        assert_eq!(app.external_statusline(), Some("async-status-ok"));
    }
}
