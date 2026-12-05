//! Session persistence, rewind, and fork operations for [`Agent`].

use std::sync::{Arc, Mutex};

use super::Agent;
use crate::message::Message;
use crate::session::{SessionError, SessionStore, is_user_turn};

impl Agent {
    /// Returns the attached [`SessionStore`], if any.
    pub fn session_store(&self) -> Option<&Arc<Mutex<SessionStore>>> {
        self.runtime.session.as_ref().map(|(store, _)| store)
    }

    /// Switches the active session to `session_id`, reloading [`Agent::history`] from SQLite's
    /// active view of that session and returning the loaded messages.
    pub fn switch_session(&mut self, session_id: &str) -> Result<Vec<Message>, SessionError> {
        let Some((store, _)) = &self.runtime.session else {
            return Err(SessionError::NotFound {
                id: session_id.to_owned(),
            });
        };

        let active_messages = {
            let guard = crate::lock_unpoisoned(store);
            if guard.get_session(session_id)?.is_none() {
                return Err(SessionError::NotFound {
                    id: session_id.to_owned(),
                });
            }
            guard.load_active_messages(session_id)?
        };

        self.history.clone_from(&active_messages);
        self.runtime.session = Some((Arc::clone(store), session_id.to_owned()));
        Ok(active_messages)
    }

    /// Appends `message` to the attached [`SessionStore`](crate::session::SessionStore), or
    /// succeeds as a no-op when no session is attached.
    pub fn append_session_message(&self, message: &Message) -> Result<(), SessionError> {
        if let Some((store, session_id)) = &self.runtime.session {
            crate::lock_unpoisoned(store).append_message(session_id, message)?;
        }
        Ok(())
    }

    /// Rewinds the conversation to the zero-based `user_turn_index`. When a
    /// [`SessionStore`](crate::session::SessionStore) is attached, SQLite is rewound and
    /// [`Agent::history`] is reloaded from the active session view so post-compaction rewinds stay
    /// in sync and a storage failure leaves [`Agent::history`] unchanged. Returns the number of
    /// removed messages.
    pub fn rewind_to_user_message(
        &mut self,
        user_turn_index: usize,
    ) -> Result<usize, SessionError> {
        self.rewind_user_message_inner(user_turn_index, false)
    }

    /// Rewinds the conversation to before the zero-based `user_turn_index`, deleting that user turn
    /// and all subsequent messages. When a [`SessionStore`](crate::session::SessionStore) is
    /// attached, SQLite is rewound and [`Agent::history`] is reloaded from the active session view
    /// so post-compaction rewinds stay in sync and a storage failure leaves [`Agent::history`]
    /// unchanged. Returns the number of removed messages.
    pub fn rewind_before_user_message(
        &mut self,
        user_turn_index: usize,
    ) -> Result<usize, SessionError> {
        self.rewind_user_message_inner(user_turn_index, true)
    }

    /// Forks the attached session into a new session and switches the active session ID to the
    /// fork.
    ///
    /// When `user_turn_index` is `Some(idx)`, the fork includes messages up to and including that
    /// zero-based human user turn. Reloads [`Agent::history`] from SQLite's active view of the
    /// forked session so post-compaction forks stay in sync. Returns `Ok(None)` when no
    /// [`SessionStore`](crate::session::SessionStore) is attached.
    pub fn fork_session(
        &mut self,
        user_turn_index: Option<usize>,
    ) -> Result<Option<String>, SessionError> {
        let Some((store, session_id)) = &self.runtime.session else {
            return Ok(None);
        };

        let (new_id, active_messages) = {
            let guard = crate::lock_unpoisoned(store);
            let new_id = match user_turn_index {
                Some(idx) => guard.fork_session_at_user_turn(session_id, idx)?,
                None => guard.fork_session(session_id, None)?,
            };
            let active_messages = guard.load_active_messages(&new_id)?;
            (new_id, active_messages)
        };

        self.history = active_messages;
        self.runtime.session = Some((Arc::clone(store), new_id.clone()));
        Ok(Some(new_id))
    }

    fn rewind_user_message_inner(
        &mut self,
        user_turn_index: usize,
        delete_target: bool,
    ) -> Result<usize, SessionError> {
        if let Some((store, session_id)) = &self.runtime.session {
            let guard = crate::lock_unpoisoned(store);
            let deleted = if delete_target {
                guard.rewind_before_user_turn(session_id, user_turn_index)?
            } else {
                guard.rewind_to_user_turn(session_id, user_turn_index)?
            };
            self.history = guard.load_active_messages(session_id)?;
            return Ok(deleted);
        }

        let user_turn_indices: Vec<usize> = self
            .history
            .iter()
            .enumerate()
            .filter_map(|(idx, message)| is_user_turn(message).then_some(idx))
            .collect();

        let Some(&target_idx) = user_turn_indices.get(user_turn_index) else {
            return Err(SessionError::InvalidRewindTarget {
                session_id: String::new(),
                user_turn_index,
                available_turns: user_turn_indices.len(),
            });
        };

        let keep_len = if delete_target {
            target_idx
        } else {
            target_idx + 1
        };
        let removed = self.history.len() - keep_len;
        self.history.truncate(keep_len);
        Ok(removed)
    }
}
