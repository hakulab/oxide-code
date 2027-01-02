mod btw_side;
mod commands;
mod idle_recap;
mod loop_events;
mod plugin_loading;
mod prompt_suggest;
mod prompt_wait;
mod rewind_restore;
mod sessions;
mod today_cost;

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::bail;
use async_trait::async_trait;
use crossterm::event::{Event, KeyCode};
use futures_util::{Stream, stream};
use ox_core::agent::{AgentEventStream, CancellationToken, SteeringReceiver};
use ox_core::compaction::CompactionError;
use ox_core::doctor::{DoctorCheck, DoctorCheckStatus, DoctorReport, DoctorRunner};
use ox_core::hooks::HookInput;
use ox_core::message::Message;
use ox_core::session::{ForkPoint, SessionRecord, SessionStore};
use ox_core::subagent::ForkedSession;
use ox_protocol::plugin::HostCompleteParams;
use ratatui::Terminal;
use ratatui::backend::{Backend, TestBackend};
use tokio::sync::mpsc;

use super::{
    CompactPrepared, CompleteFuture, DetachedCompactFuture, EditorOutcome, PluginReloadOutcome,
    PluginReloader, PreparedPlugins, RunnerHost, SinglePluginReloadOutcome, StatuslineRefresher,
    SyncOutputBackend, apply_statusline_result,
};
use crate::app::App;
use crate::clipboard::{CopySummary, copy_to_clipboard};
use crate::input::overlay::Overlay;
use crate::render::statusline::{
    HitRegionAction, RenderedStatusline, StatusLineOutput, SurfaceHitRegion,
};
use crate::test_support::{buffer_text, ctrl, key, test_app};

macro_rules! delegate_test_backend_methods {
    () => {
        type Error = std::io::Error;

        fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
        where
            I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
        {
            self.inner.draw(content).map_err(|e| match e {})
        }

        fn hide_cursor(&mut self) -> Result<(), Self::Error> {
            self.inner.hide_cursor().map_err(|e| match e {})
        }

        fn show_cursor(&mut self) -> Result<(), Self::Error> {
            self.inner.show_cursor().map_err(|e| match e {})
        }

        fn get_cursor_position(&mut self) -> Result<ratatui::layout::Position, Self::Error> {
            self.inner.get_cursor_position().map_err(|e| match e {})
        }

        fn set_cursor_position<Pos: Into<ratatui::layout::Position>>(
            &mut self,
            position: Pos,
        ) -> Result<(), Self::Error> {
            self.inner
                .set_cursor_position(position)
                .map_err(|e| match e {})
        }

        fn clear(&mut self) -> Result<(), Self::Error> {
            self.inner.clear().map_err(|e| match e {})
        }

        fn clear_region(
            &mut self,
            clear_type: ratatui::backend::ClearType,
        ) -> Result<(), Self::Error> {
            self.inner.clear_region(clear_type).map_err(|e| match e {})
        }

        fn size(&self) -> Result<ratatui::layout::Size, Self::Error> {
            self.inner.size().map_err(|e| match e {})
        }

        fn window_size(&mut self) -> Result<ratatui::backend::WindowSize, Self::Error> {
            self.inner.window_size().map_err(|e| match e {})
        }
    };
}

use delegate_test_backend_methods;

const RUN_LOOP_TEST_TIMEOUT: Duration = Duration::from_secs(5);

type BoxedStartTurn<'a> =
    Box<dyn FnMut(Vec<Message>, SteeringReceiver, CancellationToken) -> AgentEventStream + 'a>;
type BoxedEphemeralFork<'a> = Box<
    dyn FnMut(Vec<Message>, String, CancellationToken) -> Result<AgentEventStream, String> + 'a,
>;
type BoxedSideTurn<'a> = Box<
    dyn FnMut(
            Vec<Message>,
            String,
            Option<String>,
            CancellationToken,
        ) -> Result<ox_core::subagent::SpawnRun, String>
        + 'a,
>;
type BoxedPersistTurn<'a> = Box<dyn FnMut(&[Message], usize, bool) -> Result<(), String> + 'a>;
type BoxedPersistSide<'a> =
    Box<dyn FnMut(Option<&str>, &[Message], usize, bool) -> Result<(), String> + 'a>;
type BoxedRewind<'a> = Box<dyn FnMut(usize) -> Result<(), String> + 'a>;
type BoxedResetContextFill<'a> = Box<dyn FnMut() + 'a>;
type BoxedResetSessionState<'a> = Box<dyn FnMut() + 'a>;
type BoxedEnsureSession<'a> =
    Box<dyn FnMut(&str, &str, &str) -> Result<Option<String>, String> + 'a>;
type BoxedDetachSession<'a> = Box<dyn FnMut() + 'a>;
type BoxedEditor<'a, B> =
    Box<dyn FnMut(&mut Terminal<B>, &str) -> anyhow::Result<EditorOutcome> + 'a>;
type BoxedFork<'a> = Box<
    dyn FnMut(Option<&str>, ForkPoint, Option<&str>) -> anyhow::Result<Option<ForkedSession>> + 'a,
>;
type BoxedSwitch<'a> = Box<dyn FnMut(&str) -> anyhow::Result<(Vec<Message>, bool)> + 'a>;
type BoxedStartCompact<'a> = Box<
    dyn FnMut(
            Vec<Message>,
            ox_core::compaction::CompactionTrigger,
            Option<String>,
            CancellationToken,
        ) -> Option<DetachedCompactFuture>
        + 'a,
>;
type BoxedComplete<'a> =
    Box<dyn FnMut(HostCompleteParams, CancellationToken) -> Option<CompleteFuture> + 'a>;
type BoxedApplyPlugins<'a> = Box<dyn FnMut(PreparedPlugins) -> PluginReloadOutcome + 'a>;
type BoxedApplySinglePlugin<'a> =
    Box<dyn FnMut(&str, PreparedPlugins) -> SinglePluginReloadOutcome + 'a>;
type BoxedApplyServiceRestart<'a> =
    Box<dyn FnMut(&str, Option<Vec<ox_core::prompt::PromptSection>>) + 'a>;
type BoxedTerminalHook<'a, B> = Box<dyn FnMut(&mut Terminal<B>) -> anyhow::Result<()> + 'a>;
type BoxedPromptWait<'a> = Box<dyn FnMut(HookInput) + 'a>;
type BoxedSetSessionMode<'a> = Box<dyn FnMut(ox_core::permissions::SessionMode) + 'a>;
type BoxedSetMouseCapture<'a, B> =
    Box<dyn FnMut(&mut Terminal<B>, bool) -> anyhow::Result<()> + 'a>;
type BoxedCopyToClipboard<'a> = Box<dyn FnMut(&str) -> io::Result<CopySummary> + 'a>;
type BoxedInjectDaemonContext<'a> = Box<dyn FnMut(String) -> Option<Result<(), String>> + 'a>;
type BoxedInvokeDaemonPluginCommand<'a> = Box<
    dyn FnMut(
            super::host::DaemonPluginCommandRequest,
            &tokio::sync::mpsc::UnboundedSender<super::BackgroundEvent>,
        ) -> bool
        + 'a,
>;

type BoxedAsyncPersistTurn<'a> =
    Box<dyn FnMut(Vec<Message>, usize, bool) -> super::host::PersistMessagesFuture<'a> + 'a>;
type BoxedAsyncRewind<'a> = Box<dyn FnMut(usize) -> super::host::RewindFuture<'a> + 'a>;
type BoxedAsyncEnsureSession<'a> =
    Box<dyn FnMut(String, String, String) -> super::host::EnsureSessionFuture<'a> + 'a>;
type BoxedAsyncSwitch<'a> = Box<dyn FnMut(String) -> super::host::SwitchSessionFuture<'a> + 'a>;

pub(super) struct TestHost<'a, B: Backend> {
    start_turn: BoxedStartTurn<'a>,
    start_ephemeral_fork: BoxedEphemeralFork<'a>,
    start_side_turn: BoxedSideTurn<'a>,
    persist_turn_messages: BoxedPersistTurn<'a>,
    persist_turn_messages_async: Option<BoxedAsyncPersistTurn<'a>>,
    persist_side_messages: BoxedPersistSide<'a>,
    on_rewind: BoxedRewind<'a>,
    on_rewind_async: Option<BoxedAsyncRewind<'a>>,
    daemon_mode: bool,
    on_inject_daemon_context: BoxedInjectDaemonContext<'a>,
    on_reset_context_fill: BoxedResetContextFill<'a>,
    on_reset_session_state: BoxedResetSessionState<'a>,
    on_sync_context_metadata: Box<dyn Fn(&mut App) + 'a>,
    ensure_session: BoxedEnsureSession<'a>,
    ensure_session_async: Option<BoxedAsyncEnsureSession<'a>>,
    detach_session: BoxedDetachSession<'a>,
    close_side_session: Box<dyn FnMut(Option<String>) + 'a>,
    open_editor: BoxedEditor<'a, B>,
    fork_session: BoxedFork<'a>,
    switch_session: BoxedSwitch<'a>,
    switch_session_async: Option<BoxedAsyncSwitch<'a>>,
    idle_compaction_config: Option<(Duration, u64)>,
    start_compact: BoxedStartCompact<'a>,
    start_complete: BoxedComplete<'a>,
    plugin_reloader: Option<Arc<dyn PluginReloader>>,
    doctor_runner: Option<Arc<dyn DoctorRunner>>,
    on_apply_prepared_plugins: BoxedApplyPlugins<'a>,
    on_apply_single_plugin: BoxedApplySinglePlugin<'a>,
    on_apply_service_restart: BoxedApplyServiceRestart<'a>,
    on_suspend: BoxedTerminalHook<'a, B>,
    on_resume: BoxedTerminalHook<'a, B>,
    on_prompt_wait: BoxedPromptWait<'a>,
    has_permission_classifier: Box<dyn Fn() -> bool + 'a>,
    on_set_session_mode: BoxedSetSessionMode<'a>,
    on_set_max_parallel_tool_calls: Box<dyn FnMut(Option<usize>) + 'a>,
    on_set_mouse_capture: BoxedSetMouseCapture<'a, B>,
    on_copy_to_clipboard: BoxedCopyToClipboard<'a>,
    on_invoke_daemon_plugin_command: BoxedInvokeDaemonPluginCommand<'a>,
}

impl<B: Backend> Default for TestHost<'_, B> {
    fn default() -> Self {
        Self {
            start_turn: Box::new(|_, _, _| Box::pin(stream::empty())),
            start_ephemeral_fork: Box::new(|_, _, _| Ok(Box::pin(stream::empty()))),
            start_side_turn: Box::new(|_, _, session_id, _| {
                Ok(ox_core::subagent::SpawnRun {
                    stream: Box::pin(stream::empty()),
                    session_id,
                    model: ox_core::test_support::TEST_MODEL.to_owned(),
                    provider: None,
                    pricing: None,
                    resolution: ox_core::subagent::ModelResolution::Inherited,
                })
            }),
            persist_turn_messages: Box::new(|_, _, _| Ok(())),
            persist_turn_messages_async: None,
            persist_side_messages: Box::new(|_, _, _, _| Ok(())),
            on_rewind: Box::new(|_| Ok(())),
            on_rewind_async: None,
            daemon_mode: false,
            on_inject_daemon_context: Box::new(|_| None),
            on_reset_context_fill: Box::new(|| {}),
            on_reset_session_state: Box::new(|| {}),
            on_sync_context_metadata: Box::new(|_| {}),
            ensure_session: Box::new(|_, _, _| Ok(None)),
            ensure_session_async: None,
            detach_session: Box::new(|| {}),
            close_side_session: Box::new(|_| {}),
            open_editor: Box::new(|_, initial| Ok(EditorOutcome::Updated(initial.to_owned()))),
            fork_session: Box::new(|_, _, _| Ok(None)),
            switch_session: Box::new(|_| bail!("no session store configured")),
            switch_session_async: None,
            idle_compaction_config: None,
            start_compact: Box::new(|_, _, _, _| None),
            start_complete: Box::new(|_, _| None),
            plugin_reloader: None,
            doctor_runner: None,
            on_apply_prepared_plugins: Box::new(|_| PluginReloadOutcome::default()),
            on_apply_single_plugin: Box::new(|_, _| SinglePluginReloadOutcome::default()),
            on_apply_service_restart: Box::new(|_, _| {}),
            on_suspend: Box::new(|_| Ok(())),
            on_resume: Box::new(|_| Ok(())),
            on_prompt_wait: Box::new(|_| {}),
            has_permission_classifier: Box::new(|| false),
            on_set_session_mode: Box::new(|_| {}),
            on_set_max_parallel_tool_calls: Box::new(|_| {}),
            on_set_mouse_capture: Box::new(|_, _| Ok(())),
            on_copy_to_clipboard: Box::new(|text| copy_to_clipboard(&mut io::sink(), text)),
            on_invoke_daemon_plugin_command: Box::new(|_, _| false),
        }
    }
}

impl<B: Backend> RunnerHost<B> for TestHost<'_, B> {
    fn start_turn(
        &mut self,
        messages: Vec<Message>,
        steering: SteeringReceiver,
        cancel: CancellationToken,
        _detach: ox_core::agent::DetachHandle,
        _prompt_origin: ox_core::agent::SteeringOrigin,
    ) -> AgentEventStream {
        (self.start_turn)(messages, steering, cancel)
    }

    fn start_ephemeral_fork(
        &mut self,
        history: Vec<Message>,
        prompt: String,
        cancel: CancellationToken,
    ) -> Result<AgentEventStream, String> {
        (self.start_ephemeral_fork)(history, prompt, cancel)
    }

    fn start_side_turn(
        &mut self,
        history: Vec<Message>,
        prompt: String,
        session_id: Option<String>,
        cancel: CancellationToken,
    ) -> super::host::StartSideTurnFuture<'_> {
        let result = (self.start_side_turn)(history, prompt, session_id, cancel);
        Box::pin(std::future::ready(result))
    }

    fn persist_turn_messages<'a>(
        &'a mut self,
        messages: &'a [Message],
        persisted_prefix_len: usize,
        compacted: bool,
    ) -> super::host::PersistMessagesFuture<'a> {
        if let Some(async_fn) = self.persist_turn_messages_async.as_mut() {
            return async_fn(messages.to_vec(), persisted_prefix_len, compacted);
        }
        let result = (self.persist_turn_messages)(messages, persisted_prefix_len, compacted);
        Box::pin(std::future::ready(result))
    }

    fn persist_side_messages<'a>(
        &'a mut self,
        session_id: Option<&'a str>,
        messages: &'a [Message],
        prefix_len: usize,
        compacted: bool,
    ) -> super::host::PersistMessagesFuture<'a> {
        let result = (self.persist_side_messages)(session_id, messages, prefix_len, compacted);
        Box::pin(std::future::ready(result))
    }

    fn on_rewind(&mut self, turn_index: usize) -> super::host::RewindFuture<'_> {
        if let Some(async_fn) = self.on_rewind_async.as_mut() {
            return async_fn(turn_index);
        }
        let result = (self.on_rewind)(turn_index);
        Box::pin(std::future::ready(result))
    }

    fn is_daemon_mode(&self) -> bool {
        self.daemon_mode
    }

    fn inject_daemon_context(&mut self, content: String) -> Option<Result<(), String>> {
        (self.on_inject_daemon_context)(content)
    }

    fn invoke_daemon_plugin_command(
        &mut self,
        req: super::host::DaemonPluginCommandRequest,
        tx: &tokio::sync::mpsc::UnboundedSender<super::BackgroundEvent>,
    ) -> bool {
        (self.on_invoke_daemon_plugin_command)(req, tx)
    }

    fn sync_context_metadata(&self, app: &mut App) {
        (self.on_sync_context_metadata)(app);
    }

    fn reset_context_fill(&mut self) {
        (self.on_reset_context_fill)();
    }

    fn reset_session_state(&mut self) {
        (self.on_reset_session_state)();
    }

    fn ensure_session<'a>(
        &'a mut self,
        title: &'a str,
        model: &'a str,
        working_dir: &'a str,
    ) -> super::host::EnsureSessionFuture<'a> {
        if let Some(async_fn) = self.ensure_session_async.as_mut() {
            return async_fn(title.to_owned(), model.to_owned(), working_dir.to_owned());
        }
        let result = (self.ensure_session)(title, model, working_dir);
        Box::pin(std::future::ready(result))
    }

    fn detach_session(&mut self) {
        (self.detach_session)();
    }

    fn close_side_session(&mut self, session_id: Option<&str>) {
        (self.close_side_session)(session_id.map(str::to_owned));
    }

    fn open_editor(
        &mut self,
        terminal: &mut Terminal<B>,
        initial: &str,
    ) -> anyhow::Result<EditorOutcome> {
        (self.open_editor)(terminal, initial)
    }

    fn fork_session<'a>(
        &'a mut self,
        source_id: Option<&'a str>,
        at: ForkPoint,
        title: Option<&'a str>,
        _read_only: bool,
    ) -> super::host::ForkSessionFuture<'a> {
        let result = (self.fork_session)(source_id, at, title);
        Box::pin(std::future::ready(result))
    }

    fn switch_session<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> super::host::SwitchSessionFuture<'a> {
        if let Some(async_fn) = self.switch_session_async.as_mut() {
            return async_fn(session_id.to_owned());
        }
        let result = (self.switch_session)(session_id);
        Box::pin(std::future::ready(result))
    }

    fn idle_compaction_config(&self) -> Option<(Duration, u64)> {
        self.idle_compaction_config
    }

    fn start_compact(
        &mut self,
        messages: Vec<Message>,
        trigger: ox_core::compaction::CompactionTrigger,
        focus: Option<String>,
        cancel: CancellationToken,
    ) -> Option<DetachedCompactFuture> {
        (self.start_compact)(messages, trigger, focus, cancel)
    }

    fn commit_compact<'a>(
        &'a mut self,
        prepared: CompactPrepared,
        messages: &'a mut Vec<Message>,
    ) -> super::host::CommitCompactFuture<'a> {
        let result = match prepared {
            CompactPrepared::Mock {
                next_messages,
                outcome,
                ..
            } => {
                *messages = next_messages;
                Ok(*outcome)
            }
            CompactPrepared::Agent(_) | CompactPrepared::Daemon => {
                Err(CompactionError::NothingToCompact)
            }
        };
        Box::pin(std::future::ready(result))
    }

    fn start_complete(
        &mut self,
        params: HostCompleteParams,
        cancel: CancellationToken,
    ) -> Option<CompleteFuture> {
        (self.start_complete)(params, cancel)
    }

    fn plugin_reloader(&self) -> Option<Arc<dyn PluginReloader>> {
        self.plugin_reloader.clone()
    }

    fn doctor_runner(&self) -> Option<Arc<dyn DoctorRunner>> {
        self.doctor_runner.clone()
    }

    fn apply_prepared_plugins(&mut self, prepared: PreparedPlugins) -> PluginReloadOutcome {
        (self.on_apply_prepared_plugins)(prepared)
    }

    fn has_permission_classifier(&self) -> bool {
        (self.has_permission_classifier)()
    }

    fn apply_prepared_single_plugin(
        &mut self,
        name: &str,
        prepared: PreparedPlugins,
    ) -> SinglePluginReloadOutcome {
        (self.on_apply_single_plugin)(name, prepared)
    }

    fn apply_service_restart(
        &mut self,
        plugin_name: &str,
        refreshed_prompt_sections: Option<Vec<ox_core::prompt::PromptSection>>,
    ) {
        (self.on_apply_service_restart)(plugin_name, refreshed_prompt_sections);
    }

    fn on_suspend(&mut self, terminal: &mut Terminal<B>) -> anyhow::Result<()> {
        (self.on_suspend)(terminal)
    }

    fn on_resume(&mut self, terminal: &mut Terminal<B>) -> anyhow::Result<()> {
        (self.on_resume)(terminal)
    }

    fn on_prompt_wait(&mut self, input: HookInput) {
        (self.on_prompt_wait)(input);
    }

    fn set_session_mode(&mut self, mode: ox_core::permissions::SessionMode) {
        (self.on_set_session_mode)(mode);
    }

    fn set_max_parallel_tool_calls(&mut self, limit: Option<usize>) {
        (self.on_set_max_parallel_tool_calls)(limit);
    }

    fn set_mouse_capture(
        &mut self,
        terminal: &mut Terminal<B>,
        enabled: bool,
    ) -> anyhow::Result<()> {
        (self.on_set_mouse_capture)(terminal, enabled)
    }

    fn copy_to_clipboard(&mut self, text: &str) -> io::Result<CopySummary> {
        (self.on_copy_to_clipboard)(text)
    }
}

fn test_forked_session(id: &str, messages: Vec<Message>) -> ForkedSession {
    ForkedSession {
        record: SessionRecord {
            id: id.to_owned(),
            title: "Forked".to_owned(),
            model: ox_core::test_support::TEST_MODEL.to_owned(),
            working_dir: ".".to_owned(),
            parent_session_id: None,
            forked_from_seq: None,
            created_at: 0,
            updated_at: 0,
            archived_at: None,
            cost_micros: None,
        },
        messages,
    }
}

fn fork_from_store(
    store: &Arc<Mutex<SessionStore>>,
    source_id: &str,
    at: ForkPoint,
    title: Option<&str>,
) -> anyhow::Result<Option<ForkedSession>> {
    let guard = store.lock().expect("lock store");
    let record = guard.fork_session_with_title(source_id, at, title)?;
    let messages = guard.load_hydrated_active_messages(&record.id)?;
    Ok(Some(ForkedSession { record, messages }))
}

async fn run_test_loop<'a, B, S, F, R, E>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    events: &mut S,
    start_turn: F,
    on_rewind: R,
    open_editor: E,
) -> anyhow::Result<()>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    S: Stream<Item = io::Result<Event>> + Unpin,
    F: FnMut(Vec<Message>, SteeringReceiver, CancellationToken) -> AgentEventStream + 'a,
    R: FnMut(usize) -> Result<(), String> + 'a,
    E: FnMut(&mut Terminal<B>, &str) -> anyhow::Result<EditorOutcome> + 'a,
{
    let mut signals = stream::pending();
    super::run_loop(
        terminal,
        app,
        events,
        &mut signals,
        TestHost {
            start_turn: Box::new(start_turn),
            on_rewind: Box::new(on_rewind),
            open_editor: Box::new(open_editor),
            ..TestHost::default()
        },
    )
    .await
}

async fn run_loop_with_noop_handlers<B, S>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    events: &mut S,
) -> anyhow::Result<()>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    S: Stream<Item = io::Result<Event>> + Unpin,
{
    let mut signals = stream::pending();
    super::run_loop(
        terminal,
        app,
        events,
        &mut signals,
        TestHost::<B>::default(),
    )
    .await
}

struct QuitOnRenderBackend<P> {
    inner: TestBackend,
    predicate: P,
    quit_tx: Option<mpsc::UnboundedSender<io::Result<Event>>>,
    send_ctrl_c: bool,
    draw_count: usize,
}

impl<P: Fn(&str) -> bool> QuitOnRenderBackend<P> {
    fn new(
        width: u16,
        height: u16,
        quit_tx: mpsc::UnboundedSender<io::Result<Event>>,
        predicate: P,
    ) -> Self {
        Self {
            inner: TestBackend::new(width, height),
            predicate,
            quit_tx: Some(quit_tx),
            send_ctrl_c: true,
            draw_count: 0,
        }
    }

    fn close_on_render(
        width: u16,
        height: u16,
        quit_tx: mpsc::UnboundedSender<io::Result<Event>>,
        predicate: P,
    ) -> Self {
        Self {
            inner: TestBackend::new(width, height),
            predicate,
            quit_tx: Some(quit_tx),
            send_ctrl_c: false,
            draw_count: 0,
        }
    }
}

impl<P: Fn(&str) -> bool> Backend for QuitOnRenderBackend<P> {
    delegate_test_backend_methods!();

    fn flush(&mut self) -> Result<(), Self::Error> {
        let Ok(()) = self.inner.flush();
        self.draw_count += 1;
        if self.quit_tx.is_some()
            && (self.predicate)(&buffer_text(self.inner.buffer()))
            && let Some(tx) = self.quit_tx.take()
            && self.send_ctrl_c
        {
            _ = tx.send(Ok(Event::Key(ctrl('c'))));
            _ = tx.send(Ok(Event::Key(ctrl('c'))));
        }
        Ok(())
    }
}

impl<P: Fn(&str) -> bool> super::SyncOutputBackend for QuitOnRenderBackend<P> {}

struct SnapshotBackend {
    inner: TestBackend,
    frames_tx: mpsc::UnboundedSender<String>,
}

impl SnapshotBackend {
    fn new(width: u16, height: u16, frames_tx: mpsc::UnboundedSender<String>) -> Self {
        Self {
            inner: TestBackend::new(width, height),
            frames_tx,
        }
    }
}

impl Backend for SnapshotBackend {
    delegate_test_backend_methods!();

    fn flush(&mut self) -> Result<(), Self::Error> {
        let Ok(()) = self.inner.flush();
        _ = self.frames_tx.send(buffer_text(self.inner.buffer()));
        Ok(())
    }
}

impl super::SyncOutputBackend for SnapshotBackend {}

async fn wait_for_frame<P>(
    frames_rx: &mut mpsc::UnboundedReceiver<String>,
    mut predicate: P,
    context: &str,
) -> String
where
    P: FnMut(&str) -> bool,
{
    tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, async {
        while let Some(frame) = frames_rx.recv().await {
            if predicate(&frame) {
                return frame;
            }
        }
        panic!("frame channel closed before rendering {context}");
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for rendered frame: {context}"))
}

async fn wait_for_frame_containing(
    frames_rx: &mut mpsc::UnboundedReceiver<String>,
    needle: &str,
) -> String {
    wait_for_frame(frames_rx, |frame| frame.contains(needle), needle).await
}

struct CountingDoctorRunner {
    runs: AtomicUsize,
}

#[async_trait]
impl DoctorRunner for CountingDoctorRunner {
    async fn run(&self) -> Result<DoctorReport, String> {
        let count = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(DoctorReport {
            checks: vec![DoctorCheck {
                name: "environment".into(),
                status: DoctorCheckStatus::Pass,
                summary: format!("run #{count}"),
                details: vec![format!("pass count {count}")],
            }],
        })
    }
}

#[tokio::test]
async fn run_loop_executes_doctor_overlay_and_reruns_in_place() {
    let runner = Arc::new(CountingDoctorRunner {
        runs: AtomicUsize::new(0),
    });
    let mut app = test_app();
    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let rerun_tx = Mutex::new(Some(tx.clone()));
    let backend = QuitOnRenderBackend::close_on_render(80, 18, tx.clone(), move |text| {
        if text.contains("run #1")
            && let Some(sender) = rerun_tx.lock().expect("lock rerun_tx").take()
        {
            _ = sender.send(Ok(Event::Key(key('R'))));
            return false;
        }
        text.contains("run #2")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    for ch in "/doctor".chars() {
        _ = tx.send(Ok(Event::Key(key(ch))));
    }
    _ = tx.send(Ok(Event::Key(key(KeyCode::Enter))));
    drop(tx);

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let mut signals = Box::pin(stream::pending());
    let host = TestHost {
        doctor_runner: Some(Arc::clone(&runner) as Arc<dyn DoctorRunner>),
        ..TestHost::default()
    };

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        super::run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should finish before timeout")
    .expect("run_loop should execute /doctor and rerun on R");

    assert_eq!(runner.runs.load(Ordering::SeqCst), 2);
    assert!(matches!(app.overlay(), Some(Overlay::Inspector(_))));
}

#[test]
fn apply_statusline_result_returns_true_when_only_regions_change() {
    let mut app = test_app();
    let mut refresher = StatuslineRefresher::new();
    let initial = RenderedStatusline::from_output(&StatusLineOutput {
        lines: vec!["model  21%".to_owned()],
        regions: Vec::new(),
    });
    let with_region = RenderedStatusline::from_output(&StatusLineOutput {
        lines: vec!["model  21%".to_owned()],
        regions: vec![SurfaceHitRegion {
            row: 0,
            col: 7,
            width: 3,
            height: 1,
            action: HitRegionAction::SlashCommand {
                command: "/context".to_owned(),
            },
        }],
    });

    refresher.in_flight = true;
    assert!(apply_statusline_result(
        &mut app,
        &mut refresher,
        initial.clone()
    ));
    assert!(!refresher.in_flight);
    assert_eq!(app.statusline_regions(), []);

    refresher.in_flight = true;
    assert!(!apply_statusline_result(&mut app, &mut refresher, initial));
    assert!(!refresher.in_flight);

    refresher.in_flight = true;
    assert!(apply_statusline_result(
        &mut app,
        &mut refresher,
        with_region.clone()
    ));
    assert!(!refresher.in_flight);
    assert_eq!(app.statusline_regions(), with_region.regions());
}
