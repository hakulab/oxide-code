use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ox_core::plugin::{PluginClient, PromptSuggestParams};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::app::{App, FocusTarget, NormalFocus, SessionTarget};
use crate::runner::{BackgroundEvent, LoopState};

const PROMPT_SUGGEST_DEBOUNCE: Duration = Duration::from_millis(180);
const PROMPT_SUGGEST_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
pub(in crate::runner) struct PromptSuggestTracker {
    last_seen: Option<(SessionTarget, u64)>,
    pending: Option<(SessionTarget, u64)>,
    debounce_deadline: Option<Instant>,
    in_flight: Option<JoinHandle<()>>,
}

impl PromptSuggestTracker {
    pub(in crate::runner) const fn debounce_deadline(&self) -> Option<Instant> {
        self.debounce_deadline
    }

    pub(in crate::runner) fn sync(&mut self, app: &App) {
        let current = (app.focused_target().clone(), app.draft_seq());
        if !is_prompt_suggest_eligible(app) || !has_healthy_prompt_suggest_plugin(app) {
            self.last_seen = Some(current);
            self.clear_pending();
            self.abort_in_flight();
            return;
        }

        if self.last_seen.as_ref() != Some(&current) {
            self.last_seen = Some(current.clone());
            self.abort_in_flight();
            self.pending = Some(current);
            self.debounce_deadline = Some(Instant::now() + PROMPT_SUGGEST_DEBOUNCE);
        }
    }

    fn clear_pending(&mut self) {
        self.pending = None;
        self.debounce_deadline = None;
    }

    fn abort_in_flight(&mut self) {
        if let Some(handle) = self.in_flight.take() {
            handle.abort();
        }
    }
}

impl Drop for PromptSuggestTracker {
    fn drop(&mut self) {
        self.abort_in_flight();
    }
}

pub(in crate::runner) fn flush_prompt_suggest_debounce(app: &App, state: &mut LoopState) {
    state.prompt_suggest.debounce_deadline = None;
    let Some((target, draft_seq)) = state.prompt_suggest.pending.take() else {
        return;
    };
    if app.focused_target() != &target
        || draft_seq != app.draft_seq()
        || !is_prompt_suggest_eligible(app)
    {
        return;
    }
    let Some(client) = find_healthy_prompt_suggest_plugin(app) else {
        return;
    };

    let params = PromptSuggestParams {
        draft: app.input().to_owned(),
        cursor: app.cursor(),
        cwd: app.cwd().map(PathBuf::from),
        session_id: app.session_id().map(str::to_owned),
    };
    state.prompt_suggest.abort_in_flight();
    state.prompt_suggest.in_flight = Some(spawn_prompt_suggest_request(
        client,
        target,
        draft_seq,
        params,
        state.background_tx.clone(),
    ));
}

fn spawn_prompt_suggest_request(
    client: Arc<PluginClient>,
    target: SessionTarget,
    draft_seq: u64,
    params: PromptSuggestParams,
    tx: mpsc::UnboundedSender<BackgroundEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let suggestion = match tokio::time::timeout(
            PROMPT_SUGGEST_TIMEOUT,
            client.prompt_suggest(&params),
        )
        .await
        {
            Ok(Ok(suggestion)) => suggestion,
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "prompt/suggest RPC failed");
                None
            }
            Err(_) => {
                tracing::debug!("prompt/suggest RPC timed out");
                None
            }
        };
        _ = tx.send(BackgroundEvent::PromptSuggest {
            target,
            draft_seq,
            suggestion,
        });
    })
}

fn is_prompt_suggest_eligible(app: &App) -> bool {
    app.focus_target() == FocusTarget::Normal(NormalFocus::Composer)
        && app.is_ghost_eligible()
        && !(app.tui_config().input.history.ignore_space && app.input().starts_with(' '))
}

fn has_healthy_prompt_suggest_plugin(app: &App) -> bool {
    app.plugins().iter().any(|client| {
        client.manifest().capabilities.prompt_suggest && !app.is_client_unavailable(client)
    })
}

fn find_healthy_prompt_suggest_plugin(app: &App) -> Option<Arc<PluginClient>> {
    app.plugins()
        .iter()
        .find(|client| {
            client.manifest().capabilities.prompt_suggest && !app.is_client_unavailable(client)
        })
        .cloned()
}
