use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ox_core::plugin::{PluginClient, PromptSuggestParams};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::app::{App, FocusTarget, NormalFocus};
use crate::runner::{BackgroundEvent, LoopState};

const PROMPT_SUGGEST_DEBOUNCE: Duration = Duration::from_millis(180);
const PROMPT_SUGGEST_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
pub(in crate::runner) struct PromptSuggestTracker {
    last_seen_seq: u64,
    pending_seq: Option<u64>,
    debounce_deadline: Option<Instant>,
}

impl PromptSuggestTracker {
    pub(in crate::runner) const fn debounce_deadline(&self) -> Option<Instant> {
        self.debounce_deadline
    }

    pub(in crate::runner) fn sync(&mut self, app: &App) {
        let current_seq = app.draft_seq();
        if find_healthy_prompt_suggest_plugin(app).is_none() {
            self.last_seen_seq = current_seq;
            self.clear_pending();
            return;
        }

        if !is_prompt_suggest_eligible(app) {
            self.last_seen_seq = current_seq;
            self.clear_pending();
            return;
        }

        if current_seq != self.last_seen_seq {
            self.last_seen_seq = current_seq;
            self.pending_seq = Some(current_seq);
            self.debounce_deadline = Some(Instant::now() + PROMPT_SUGGEST_DEBOUNCE);
        }
    }

    fn clear_pending(&mut self) {
        self.pending_seq = None;
        self.debounce_deadline = None;
    }
}

pub(in crate::runner) fn flush_prompt_suggest_debounce(app: &App, state: &mut LoopState) {
    state.prompt_suggest.debounce_deadline = None;
    let Some(draft_seq) = state.prompt_suggest.pending_seq.take() else {
        return;
    };
    if draft_seq != app.draft_seq() || !is_prompt_suggest_eligible(app) {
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
    spawn_prompt_suggest_request(client, draft_seq, params, state.background_tx.clone());
}

fn spawn_prompt_suggest_request(
    client: Arc<PluginClient>,
    draft_seq: u64,
    params: PromptSuggestParams,
    tx: mpsc::UnboundedSender<BackgroundEvent>,
) {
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
            draft_seq,
            suggestion,
        });
    });
}

fn is_prompt_suggest_eligible(app: &App) -> bool {
    app.focus_target() == FocusTarget::Normal(NormalFocus::Composer)
        && !app.input().is_empty()
        && app.cursor() == app.input().len()
        && app.active_trigger().is_none()
}

fn find_healthy_prompt_suggest_plugin(app: &App) -> Option<Arc<PluginClient>> {
    app.plugins()
        .iter()
        .find(|client| {
            client.manifest().capabilities.prompt_suggest && !app.is_client_unavailable(client)
        })
        .cloned()
}
