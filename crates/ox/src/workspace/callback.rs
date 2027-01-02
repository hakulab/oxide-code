//! Host callback implementation for workspace plugins.

mod requests;
mod tasks;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};

use async_trait::async_trait;
use ox_core::agent::{CancellationToken, PermissionHandler};
use ox_core::client::Wire;
use ox_core::hooks::HookRunner;
use ox_core::mailbox::AgentMailbox;
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    EnqueueDelivery, HostCallback, HostEmitHintResult, HostEnqueuePromptParams,
    HostListCommandsParams, HostListCommandsResult, HostLogLevel, HostLogParams, HostNoticeParams,
    HostRequest, HostSelectParams, HostSelectResult, PluginClient, PluginHint, PluginNoticeEvent,
    PluginNoticeSeverity, PluginTaskEvent, RpcError,
};
use ox_core::subagent::{AgentSpawner, ModelResolver, TeamHandle};
use ox_core::tools::ToolRegistry;
use ox_daemon::WorkspaceStandingHooks;
use ox_sys::sync::{read_unpoisoned, write_unpoisoned};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

use self::tasks::ActivePluginTask;
pub(crate) use self::tasks::format_auth_challenge_notice;

/// Boxed future returned by an [`EnqueuePromptHandler`].
pub(crate) type EnqueuePromptFuture =
    Pin<Box<dyn Future<Output = Result<EnqueueDelivery, String>> + Send>>;

/// Bridges `host/enqueue_prompt` requests to a live session host or standalone prompt queue.
pub(crate) type EnqueuePromptHandler =
    Arc<dyn Fn(HostEnqueuePromptParams) -> EnqueuePromptFuture + Send + Sync>;

/// Boxed future returned by a [`HostSelectHandler`].
pub(crate) type HostSelectFuture =
    Pin<Box<dyn Future<Output = Result<HostSelectResult, RpcError>> + Send>>;

/// Bridges `host/select` requests to an interactive UI host.
pub(crate) type HostSelectHandler =
    Arc<dyn Fn(HostSelectParams, Option<CancellationToken>) -> HostSelectFuture + Send + Sync>;

/// Boxed future returned by a [`HostListCommandsHandler`].
pub(crate) type HostListCommandsFuture =
    Pin<Box<dyn Future<Output = Result<HostListCommandsResult, RpcError>> + Send>>;

/// Bridges `host/list_commands` requests to the live command and keymap action catalog.
pub(crate) type HostListCommandsHandler =
    Arc<dyn Fn(HostListCommandsParams) -> HostListCommandsFuture + Send + Sync>;

const MAX_PLUGIN_STANDING_HOOKS: usize = 65_535;
const UNSCOPED_INSTANCE_ID: u64 = 0;

type NoticeKey = (String, Option<String>);
type ActiveNoticeKeys = HashMap<(u64, String), BTreeSet<NoticeKey>>;

struct WorkspaceState {
    workdir: PathBuf,
    trusted: Option<bool>,
    hooks: Option<HookRunner>,
    tools: Option<Arc<ToolRegistry>>,
    base_spawner: Option<AgentSpawner>,
    team: Option<Arc<TeamHandle>>,
    mailbox: Option<Arc<AgentMailbox>>,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
    session_mode: Arc<RwLock<SessionMode>>,
    wire: Arc<dyn Wire>,
    model: String,
    model_resolver: Option<Arc<dyn ModelResolver>>,
    active_tasks: BTreeMap<(u64, String, String), ActivePluginTask>,
    active_notice_keys: ActiveNoticeKeys,
    plugin_instances: HashMap<usize, u64>,
    standing_counts: HashMap<u64, usize>,
    last_standing_total: usize,
    workspace_standing_hooks: Option<WorkspaceStandingHooks>,
    shared_standing_hooks: Option<(Arc<AtomicUsize>, Arc<Notify>)>,
    enqueue_prompt_handler: Option<EnqueuePromptHandler>,
    select_handler: Option<HostSelectHandler>,
    list_commands_handler: Option<HostListCommandsHandler>,
    notice_tx: Option<mpsc::UnboundedSender<PluginNoticeEvent>>,
}

#[derive(Clone)]
pub(crate) struct SessionContextUpdate {
    pub(crate) workdir: PathBuf,
    pub(crate) trusted: Option<bool>,
    pub(crate) hooks: HookRunner,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) base_spawner: AgentSpawner,
    pub(crate) team: Option<Arc<TeamHandle>>,
    pub(crate) mailbox: Option<Arc<AgentMailbox>>,
    pub(crate) subagent_permission_handler: Option<Arc<dyn PermissionHandler>>,
    pub(crate) session_mode: Arc<RwLock<SessionMode>>,
    pub(crate) wire: Arc<dyn Wire>,
    pub(crate) model: String,
    pub(crate) model_resolver: Option<Arc<dyn ModelResolver>>,
}

#[derive(Clone)]
pub(crate) struct SessionCallbackSet {
    callbacks: Vec<Arc<WorkspaceHostCallback>>,
}

impl SessionCallbackSet {
    pub(crate) fn single(callback: Arc<WorkspaceHostCallback>) -> Self {
        Self {
            callbacks: vec![callback],
        }
    }

    pub(crate) fn from_callbacks(
        callbacks: impl IntoIterator<Item = Arc<WorkspaceHostCallback>>,
    ) -> Self {
        let mut unique: Vec<Arc<WorkspaceHostCallback>> = Vec::new();
        for callback in callbacks {
            if !unique
                .iter()
                .any(|existing| Arc::ptr_eq(existing, &callback))
            {
                unique.push(callback);
            }
        }
        Self { callbacks: unique }
    }

    pub(crate) fn register_session(
        &self,
        session_id: &str,
        context: &SessionContextUpdate,
        permission_handler: &Arc<dyn PermissionHandler>,
    ) -> Vec<u64> {
        self.callbacks
            .iter()
            .map(|callback| {
                callback.register_session(
                    session_id.to_owned(),
                    context.clone(),
                    Arc::clone(permission_handler),
                )
            })
            .collect()
    }

    pub(crate) fn unregister_session(&self, session_id: &str, tokens: &[u64]) {
        for (callback, &token) in self.callbacks.iter().zip(tokens) {
            callback.unregister_session(session_id, token);
        }
    }

    pub(crate) fn set_model_for_session(
        &self,
        session_id: &str,
        wire: &Arc<dyn Wire>,
        model: &str,
    ) {
        for callback in &self.callbacks {
            callback.set_model_for_session(session_id, Arc::clone(wire), model.to_owned());
        }
    }

    pub(crate) fn set_tools_for_session(
        &self,
        session_id: &str,
        hooks: &HookRunner,
        tools: &Arc<ToolRegistry>,
        base_spawner: &AgentSpawner,
    ) {
        for callback in &self.callbacks {
            callback.set_tools_for_session(
                session_id,
                hooks.clone(),
                Arc::clone(tools),
                base_spawner.clone(),
            );
        }
    }
}

pub(super) struct ReloadedRuntimeUpdate {
    pub(super) hooks: HookRunner,
    pub(super) tools: Arc<ToolRegistry>,
    pub(super) base_spawner: AgentSpawner,
    pub(super) team: Option<Arc<TeamHandle>>,
    pub(super) trusted: Option<bool>,
    pub(super) wire: Arc<dyn Wire>,
    pub(super) model: String,
    pub(super) model_resolver: Option<Arc<dyn ModelResolver>>,
}

#[derive(Clone)]
struct SessionCallbackContext {
    registration_token: u64,
    context: SessionContextUpdate,
    permission_handler: Arc<dyn PermissionHandler>,
}

pub(crate) struct WorkspaceHostCallback {
    state: RwLock<WorkspaceState>,
    sessions: RwLock<HashMap<String, SessionCallbackContext>>,
    next_registration_token: AtomicU64,
    next_plugin_instance_id: AtomicU64,
    session_id: Arc<RwLock<Option<String>>>,
    hint_tx: Option<mpsc::UnboundedSender<(String, PluginHint)>>,
    task_event_tx: Option<mpsc::UnboundedSender<PluginTaskEvent>>,
}

impl WorkspaceHostCallback {
    pub(crate) fn new(
        workdir: PathBuf,
        wire: Arc<dyn Wire>,
        model: String,
        model_resolver: Option<Arc<dyn ModelResolver>>,
        hint_tx: Option<mpsc::UnboundedSender<(String, PluginHint)>>,
    ) -> Self {
        Self {
            state: RwLock::new(WorkspaceState {
                workdir,
                trusted: None,
                hooks: None,
                tools: None,
                base_spawner: None,
                team: None,
                mailbox: None,
                permission_handler: None,
                session_mode: Arc::new(RwLock::new(SessionMode::default())),
                wire,
                model,
                model_resolver,
                active_tasks: BTreeMap::new(),
                active_notice_keys: HashMap::new(),
                plugin_instances: HashMap::new(),
                standing_counts: HashMap::new(),
                last_standing_total: 0,
                workspace_standing_hooks: None,
                shared_standing_hooks: None,
                enqueue_prompt_handler: None,
                select_handler: None,
                list_commands_handler: None,
                notice_tx: None,
            }),
            sessions: RwLock::new(HashMap::new()),
            next_registration_token: AtomicU64::new(1),
            next_plugin_instance_id: AtomicU64::new(1),
            session_id: Arc::new(RwLock::new(None)),
            hint_tx,
            task_event_tx: None,
        }
    }

    #[must_use]
    pub(super) fn with_task_event_sender(
        mut self,
        tx: Option<mpsc::UnboundedSender<PluginTaskEvent>>,
    ) -> Self {
        self.task_event_tx = tx;
        self
    }

    pub(crate) fn register_session(
        &self,
        session_id: String,
        context: SessionContextUpdate,
        permission_handler: Arc<dyn PermissionHandler>,
    ) -> u64 {
        let registration_token = self.next_registration_token.fetch_add(1, Ordering::Relaxed);
        self.write_sessions().insert(
            session_id,
            SessionCallbackContext {
                registration_token,
                context,
                permission_handler,
            },
        );
        registration_token
    }

    pub(crate) fn unregister_session(&self, session_id: &str, token: u64) {
        let mut sessions = self.write_sessions();
        if sessions
            .get(session_id)
            .is_some_and(|entry| entry.registration_token == token)
        {
            sessions.remove(session_id);
        }
    }

    pub(crate) fn set_trusted(&self, trusted: Option<bool>) {
        self.write_state().trusted = trusted;
    }

    pub(crate) fn set_hooks(&self, hooks: HookRunner) {
        self.write_state().hooks = Some(hooks);
    }

    pub(crate) fn set_tools(&self, tools: Arc<ToolRegistry>) {
        self.write_state().tools = Some(tools);
    }

    pub(crate) fn set_base_spawner(&self, spawner: AgentSpawner) {
        self.write_state().base_spawner = Some(spawner);
    }

    pub(crate) fn set_team(&self, team: Option<Arc<TeamHandle>>) {
        self.write_state().team = team;
    }

    pub(crate) fn set_mailbox(&self, mailbox: Option<Arc<AgentMailbox>>) {
        self.write_state().mailbox = mailbox;
    }

    pub(crate) fn set_permission_handler(&self, handler: Arc<dyn PermissionHandler>) {
        self.write_state().permission_handler = Some(handler);
    }

    pub(crate) fn attach_workspace_standing_hooks(&self, hooks: WorkspaceStandingHooks) {
        let mut state = self.write_state();
        if state.last_standing_total > 0 {
            hooks.store(state.last_standing_total);
        }
        state.workspace_standing_hooks = Some(hooks);
    }

    pub(crate) fn attach_shared_standing_hooks(
        &self,
        counter: Arc<AtomicUsize>,
        notify: Arc<Notify>,
    ) {
        let mut state = self.write_state();
        let current = state.last_standing_total;
        if let Some((prev_counter, prev_notify)) = state.shared_standing_hooks.take()
            && current > 0
        {
            prev_counter.fetch_sub(current, Ordering::AcqRel);
            prev_notify.notify_waiters();
        }
        if current > 0 {
            counter.fetch_add(current, Ordering::AcqRel);
            notify.notify_waiters();
        }
        state.shared_standing_hooks = Some((counter, notify));
    }

    #[cfg(test)]
    pub(crate) fn active_standing_hooks(&self) -> usize {
        self.read_state().last_standing_total
    }

    pub(crate) fn has_session(&self, session_id: &str) -> bool {
        self.read_sessions().contains_key(session_id)
            || self.current_session_id().as_deref() == Some(session_id)
    }

    pub(crate) fn registered_session_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.read_sessions().keys().cloned().collect();
        if let Some(current) = self.current_session_id()
            && !ids.iter().any(|existing| existing == &current)
        {
            ids.push(current);
        }
        ids
    }

    fn next_plugin_instance_id(&self) -> u64 {
        self.next_plugin_instance_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn register_plugin_instance(&self, client: &Arc<PluginClient>, instance_id: u64) {
        self.write_state()
            .plugin_instances
            .insert(Arc::as_ptr(client) as usize, instance_id);
    }

    pub(crate) fn update_standing_state_for(&self, instance_id: u64, active_count: usize) {
        let clamped = active_count.min(MAX_PLUGIN_STANDING_HOOKS);
        let mut state = self.write_state();
        if clamped == 0 {
            state.standing_counts.remove(&instance_id);
        } else {
            state.standing_counts.insert(instance_id, clamped);
        }
        let new_total = state
            .standing_counts
            .values()
            .copied()
            .fold(0usize, usize::saturating_add);
        let old_total = state.last_standing_total;
        if new_total == old_total {
            return;
        }
        state.last_standing_total = new_total;
        if let Some(workspace_hooks) = &state.workspace_standing_hooks {
            workspace_hooks.store(new_total);
        }
        if let Some((shared_counter, notify)) = &state.shared_standing_hooks {
            if new_total > old_total {
                shared_counter.fetch_add(new_total - old_total, Ordering::AcqRel);
            } else {
                shared_counter.fetch_sub(old_total - new_total, Ordering::AcqRel);
            }
            notify.notify_waiters();
        }
    }

    pub(crate) fn set_enqueue_prompt_handler(&self, handler: Option<EnqueuePromptHandler>) {
        self.write_state().enqueue_prompt_handler = handler;
    }

    pub(crate) fn set_select_handler(&self, handler: Option<HostSelectHandler>) {
        self.write_state().select_handler = handler;
    }

    pub(crate) fn set_list_commands_handler(&self, handler: Option<HostListCommandsHandler>) {
        self.write_state().list_commands_handler = handler;
    }

    pub(crate) fn set_notice_sender(&self, tx: Option<mpsc::UnboundedSender<PluginNoticeEvent>>) {
        self.write_state().notice_tx = tx;
    }

    pub(super) fn emit_notice(
        &self,
        instance_id: u64,
        plugin_name: &str,
        mut params: HostNoticeParams,
    ) -> bool {
        let key = params.key.trim().to_owned();
        if key.is_empty() {
            tracing::debug!(
                plugin = plugin_name,
                "ignoring host/notice notification with empty key"
            );
            return false;
        }
        params.key = key;
        params.session_id = params
            .session_id
            .map(|sid| sid.trim().to_owned())
            .filter(|sid| !sid.is_empty());
        let is_active = params
            .message
            .as_deref()
            .map(str::trim)
            .is_some_and(|msg| !msg.is_empty());
        let notice_tx = {
            let mut state = self.write_state();
            let entry_key = (instance_id, plugin_name.to_owned());
            let mut forward = true;
            if is_active {
                state
                    .active_notice_keys
                    .entry(entry_key)
                    .or_default()
                    .insert((params.key.clone(), params.session_id.clone()));
            } else {
                if let Some(keys) = state.active_notice_keys.get_mut(&entry_key) {
                    keys.retain(|(key, session_id)| {
                        !(key == &params.key
                            && (params.session_id.is_none() || session_id == &params.session_id))
                    });
                    if keys.is_empty() {
                        state.active_notice_keys.remove(&entry_key);
                    }
                }
                let still_held_by_other = state.active_notice_keys.iter().any(
                    |((other_id, other_plugin), other_keys)| {
                        *other_id != instance_id
                            && other_plugin == plugin_name
                            && other_keys.iter().any(|(key, session_id)| {
                                key == &params.key
                                    && (params.session_id.is_none()
                                        || session_id == &params.session_id)
                            })
                    },
                );
                forward = !still_held_by_other;
            }
            forward.then(|| state.notice_tx.clone()).flatten()
        };
        if let Some(tx) = notice_tx {
            _ = tx.send(PluginNoticeEvent {
                plugin_name: plugin_name.to_owned(),
                params,
            });
        }
        true
    }

    pub(super) fn clear_plugin_notices_for(&self, instance_id: u64, plugin_name: &str) {
        let (keys_to_clear, notice_tx) = {
            let mut state = self.write_state();
            let keys = state
                .active_notice_keys
                .remove(&(instance_id, plugin_name.to_owned()))
                .unwrap_or_default();
            let keys_to_clear: Vec<_> = keys
                .into_iter()
                .filter(|key_and_session| {
                    !state
                        .active_notice_keys
                        .iter()
                        .any(|((_, other_plugin), other_keys)| {
                            other_plugin == plugin_name && other_keys.contains(key_and_session)
                        })
                })
                .collect();
            (keys_to_clear, state.notice_tx.clone())
        };
        let Some(tx) = notice_tx else {
            return;
        };
        for (key, session_id) in keys_to_clear {
            _ = tx.send(PluginNoticeEvent {
                plugin_name: plugin_name.to_owned(),
                params: HostNoticeParams {
                    key,
                    message: None,
                    started_at_ms: None,
                    severity: PluginNoticeSeverity::Info,
                    session_id,
                },
            });
        }
    }

    pub(super) fn update_reloaded_runtime(&self, update: ReloadedRuntimeUpdate) {
        let mut state = self.write_state();
        state.hooks = Some(update.hooks);
        state.tools = Some(update.tools);
        state.base_spawner = Some(update.base_spawner);
        state.team = update.team;
        state.trusted = update.trusted;
        state.wire = update.wire;
        state.model = update.model;
        state.model_resolver = update.model_resolver;
    }

    pub(crate) fn set_model_for_session(
        &self,
        session_id: &str,
        wire: Arc<dyn Wire>,
        model: String,
    ) {
        if let Some(entry) = self.write_sessions().get_mut(session_id) {
            entry.context.wire = Arc::clone(&wire);
            entry.context.model.clone_from(&model);
        }
        if self.current_session_id().as_deref() != Some(session_id) {
            return;
        }
        let mut state = self.write_state();
        state.wire = wire;
        state.model = model;
    }

    pub(crate) fn set_tools_for_session(
        &self,
        session_id: &str,
        hooks: HookRunner,
        tools: Arc<ToolRegistry>,
        base_spawner: AgentSpawner,
    ) {
        if let Some(entry) = self.write_sessions().get_mut(session_id) {
            entry.context.hooks = hooks.clone();
            entry.context.tools = Arc::clone(&tools);
            entry.context.base_spawner = base_spawner.clone();
        }
        if self.current_session_id().as_deref() != Some(session_id) {
            return;
        }
        let mut state = self.write_state();
        state.hooks = Some(hooks);
        state.tools = Some(tools);
        state.base_spawner = Some(base_spawner);
    }

    #[cfg(test)]
    pub(crate) fn session_model(&self, session_id: &str) -> Option<String> {
        self.read_sessions()
            .get(session_id)
            .map(|ctx| ctx.context.model.clone())
    }

    #[cfg(test)]
    pub(crate) fn session_mode_handle_for(
        &self,
        session_id: &str,
    ) -> Option<Arc<RwLock<SessionMode>>> {
        self.read_sessions()
            .get(session_id)
            .map(|ctx| Arc::clone(&ctx.context.session_mode))
    }

    pub(crate) fn session_mode_handle(&self) -> Arc<RwLock<SessionMode>> {
        Arc::clone(&self.read_state().session_mode)
    }

    pub(crate) fn session_id_handle(&self) -> Arc<RwLock<Option<String>>> {
        Arc::clone(&self.session_id)
    }

    async fn handle_request_for(
        &self,
        instance_id: u64,
        plugin_name: &str,
        hook_plugin_name: &str,
        method: &str,
        params: Value,
        cancel: Option<CancellationToken>,
    ) -> Result<Value, RpcError> {
        match HostRequest::parse(method, params)? {
            Some(HostRequest::Log(log_params)) => Ok(Self::handle_log(&log_params)),
            Some(HostRequest::AskPermission(perm)) => {
                self.handle_ask_permission(hook_plugin_name, perm).await
            }
            Some(HostRequest::InvokeTool(invoke)) => {
                self.handle_invoke_tool(hook_plugin_name, invoke, cancel)
                    .await
            }
            Some(HostRequest::Complete(complete)) => self.handle_complete(complete, cancel).await,
            Some(HostRequest::EmitHint(hint)) => self.handle_emit_hint(plugin_name, hint),
            Some(HostRequest::SendMessage(msg)) => self.handle_send_message(plugin_name, msg).await,
            Some(HostRequest::ListPeers(params)) => self.handle_list_peers(params).await,
            Some(HostRequest::StandingState(params)) => {
                Ok(self.handle_standing_state(instance_id, params.active_count))
            }
            Some(HostRequest::Notice(params)) => {
                self.handle_notice(instance_id, hook_plugin_name, params)
            }
            Some(HostRequest::EnqueuePrompt(params)) => {
                self.handle_enqueue_prompt(plugin_name, params).await
            }
            Some(HostRequest::Select(params)) => self.handle_select(params, cancel).await,
            Some(HostRequest::ListCommands(params)) => self.handle_list_commands(params).await,
            None => Err(RpcError::method_not_found(method)),
        }
    }

    fn handle_standing_state(&self, instance_id: u64, active_count: usize) -> Value {
        self.update_standing_state_for(instance_id, active_count);
        json!({})
    }

    fn handle_notice(
        &self,
        instance_id: u64,
        plugin_name: &str,
        params: HostNoticeParams,
    ) -> Result<Value, RpcError> {
        if !self.emit_notice(instance_id, plugin_name, params) {
            return Err(RpcError::invalid_params("`key` must not be empty"));
        }
        Ok(json!({}))
    }

    fn handle_log(log_params: &HostLogParams) -> Value {
        emit_plugin_log(log_params);
        json!({})
    }

    fn handle_emit_hint(&self, plugin_name: &str, hint: PluginHint) -> Result<Value, RpcError> {
        let result = if hint.id.trim().is_empty()
            || hint.id.chars().any(char::is_control)
            || ox_tui::sanitize_plugin_hint_text(&hint.text).is_none()
        {
            HostEmitHintResult {
                accepted: false,
                reason: Some("invalid hint".to_owned()),
            }
        } else if let Some(tx) = &self.hint_tx
            && tx.send((plugin_name.to_owned(), hint)).is_ok()
        {
            HostEmitHintResult {
                accepted: true,
                reason: None,
            }
        } else {
            HostEmitHintResult {
                accepted: false,
                reason: Some("tui hint channel unavailable".to_owned()),
            }
        };
        serde_json::to_value(result).map_err(|err| {
            RpcError::internal_error(format!("failed to serialize emit_hint result: {err}"))
        })
    }

    fn read_state(&self) -> RwLockReadGuard<'_, WorkspaceState> {
        read_unpoisoned(&self.state)
    }

    fn write_state(&self) -> RwLockWriteGuard<'_, WorkspaceState> {
        write_unpoisoned(&self.state)
    }

    fn read_sessions(&self) -> RwLockReadGuard<'_, HashMap<String, SessionCallbackContext>> {
        read_unpoisoned(&self.sessions)
    }

    fn write_sessions(&self) -> RwLockWriteGuard<'_, HashMap<String, SessionCallbackContext>> {
        write_unpoisoned(&self.sessions)
    }

    fn session_context(&self, session_id: Option<&str>) -> Option<SessionCallbackContext> {
        let session_id = session_id?;
        self.read_sessions().get(session_id).cloned()
    }

    pub(super) fn resolve_mailbox(&self, session_id: Option<&str>) -> Option<Arc<AgentMailbox>> {
        if let Some(ctx) = self.session_context(session_id) {
            ctx.context.mailbox
        } else {
            self.read_state().mailbox.clone()
        }
    }

    fn current_session_id(&self) -> Option<String> {
        read_unpoisoned(&self.session_id).clone()
    }
}

impl Drop for WorkspaceHostCallback {
    fn drop(&mut self) {
        let mut state = self.write_state();
        let remaining = state.last_standing_total;
        if remaining > 0 {
            state.last_standing_total = 0;
            if let Some(workspace_hooks) = &state.workspace_standing_hooks {
                workspace_hooks.store(0);
            }
            if let Some((shared_counter, notify)) = &state.shared_standing_hooks {
                shared_counter.fetch_sub(remaining, Ordering::AcqRel);
                notify.notify_waiters();
            }
        }
    }
}

#[async_trait]
impl HostCallback for WorkspaceHostCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.handle_request_for(
            UNSCOPED_INSTANCE_ID,
            "plugin",
            "plugin",
            method,
            params,
            None,
        )
        .await
    }

    async fn handle_request_cancellable(
        &self,
        method: &str,
        params: Value,
        cancel: CancellationToken,
    ) -> Result<Value, RpcError> {
        self.handle_request_for(
            UNSCOPED_INSTANCE_ID,
            "plugin",
            "plugin",
            method,
            params,
            Some(cancel),
        )
        .await
    }

    async fn handle_notification(&self, method: &str, params: Value) {
        self.handle_notification_for(UNSCOPED_INSTANCE_ID, "plugin", "plugin", method, params);
    }

    async fn handle_disconnect(&self) {
        self.update_standing_state_for(UNSCOPED_INSTANCE_ID, 0);
        self.fail_instance_tasks(UNSCOPED_INSTANCE_ID, "plugin process disconnected");
        self.clear_plugin_notices_for(UNSCOPED_INSTANCE_ID, "plugin");
    }
}

pub(super) struct ScopedHostCallback {
    instance_id: u64,
    plugin_name: String,
    manifest_name: OnceLock<String>,
    inner: Weak<WorkspaceHostCallback>,
}

impl ScopedHostCallback {
    pub(super) fn new(plugin_name: String, inner: &Arc<WorkspaceHostCallback>) -> Self {
        let instance_id = inner.next_plugin_instance_id();
        Self {
            instance_id,
            plugin_name,
            manifest_name: OnceLock::new(),
            inner: Arc::downgrade(inner),
        }
    }

    pub(super) const fn instance_id(&self) -> u64 {
        self.instance_id
    }

    pub(super) fn set_manifest_name(&self, name: String) {
        _ = self.manifest_name.set(name);
    }

    fn effective_plugin_name(&self) -> &str {
        self.manifest_name
            .get()
            .map_or(self.plugin_name.as_str(), String::as_str)
    }
}

#[async_trait]
impl HostCallback for ScopedHostCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let Some(inner) = self.inner.upgrade() else {
            return Err(RpcError::internal_error("workspace host callback dropped"));
        };
        let hook_plugin_name = self.effective_plugin_name();
        inner
            .handle_request_for(
                self.instance_id,
                &self.plugin_name,
                hook_plugin_name,
                method,
                params,
                None,
            )
            .await
    }

    async fn handle_request_cancellable(
        &self,
        method: &str,
        params: Value,
        cancel: CancellationToken,
    ) -> Result<Value, RpcError> {
        let Some(inner) = self.inner.upgrade() else {
            return Err(RpcError::internal_error("workspace host callback dropped"));
        };
        let hook_plugin_name = self.effective_plugin_name();
        inner
            .handle_request_for(
                self.instance_id,
                &self.plugin_name,
                hook_plugin_name,
                method,
                params,
                Some(cancel),
            )
            .await
    }

    async fn handle_notification(&self, method: &str, params: Value) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        inner.handle_notification_for(
            self.instance_id,
            &self.plugin_name,
            self.effective_plugin_name(),
            method,
            params,
        );
    }

    async fn handle_disconnect(&self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let effective = self.effective_plugin_name();
        inner
            .write_state()
            .plugin_instances
            .retain(|_, id| *id != self.instance_id);
        inner.update_standing_state_for(self.instance_id, 0);
        inner.fail_instance_tasks(self.instance_id, "plugin process disconnected");
        inner.clear_plugin_notices_for(self.instance_id, effective);
    }
}

fn emit_plugin_log(params: &HostLogParams) {
    let target = params.target.as_deref().unwrap_or("plugin");
    match params.level {
        HostLogLevel::Trace => tracing::trace!(target, message = %params.message, "plugin log"),
        HostLogLevel::Debug => tracing::debug!(target, message = %params.message, "plugin log"),
        HostLogLevel::Info => tracing::info!(target, message = %params.message, "plugin log"),
        HostLogLevel::Warn => tracing::warn!(target, message = %params.message, "plugin log"),
        HostLogLevel::Error => tracing::error!(target, message = %params.message, "plugin log"),
    }
}

#[cfg(test)]
mod tests;
