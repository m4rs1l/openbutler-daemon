//! Settlement: the two forced saves, the roster publish, and the
//! admission markers that say a turn is live.

use openbutler_protocol::session::{RunState, SessionView};

use super::super::events::PublishSnapshot;
use super::super::queue::fill_queue;
use super::super::{SessionState, TurnError, TurnRequest, TurnRunner};
use crate::state::{SaveOutcome, save_session_with_baseline};

impl TurnRunner {
    pub(crate) fn save(&self, state: &mut SessionState) -> Result<(), TurnError> {
        // Every save outcome lands on the state first: callers that
        // drop the Result (periodic tick, compaction notices) still
        // surface the failure in the next publish instead of losing
        // the write silently.
        match save_session_with_baseline(&self.data_root, &state.baseline, &mut state.record, false)
        {
            Ok(SaveOutcome::Written(_)) => {
                state.baseline = state.record.clone();
                state.dirty = false;
                state.save_error = None;
                Ok(())
            }
            Ok(SaveOutcome::Skipped) => Ok(()),
            Err(error) => {
                let error: TurnError = error.into();
                state.save_error = Some(error.to_string());
                Err(error)
            }
        }
    }

    /// Publishes the current state to the roster (c3): the first call
    /// seeds `last_published`, later calls fan out the diff. The runtime
    /// view comes from the host; until one is set (boot edge) there is
    /// no legal frame to send, so the publish is skipped, not faked.
    pub(crate) fn publish_now(
        &self,
        state: &SessionState,
        turn_id: Option<&str>,
        streaming_index: Option<usize>,
        busy: bool,
    ) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let Some(runtime) = host.runtime_view(&self.session_id) else {
            return;
        };
        // What the roster shows about the queue: the live request, if
        // one waits (legacy `pendingApproval`/`pendingApprovalId`).
        let queued = self
            .approval
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut next = PublishSnapshot {
            session: SessionView {
                meta: state.record.meta.clone(),
                entries: state.record.entries.clone(),
            },
            run: RunState {
                busy,
                running_turn_id: turn_id.map(str::to_owned),
                pending_approval: queued.as_ref().map(|pending| pending.request.clone()),
                pending_approval_id: queued.as_ref().map(|pending| pending.request_id.clone()),
                pending_question: self
                    .question
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .as_ref()
                    .map(|pending| openbutler_protocol::session::PendingQuestion {
                        id: pending.question_id.clone(),
                        question: pending.text.clone(),
                        options: pending.options.clone(),
                    }),
                queued_message_count: 0,
                first_queued_message: None,
                queued_messages: Vec::new(),
                session_save_error: state.save_error.clone(),
                streaming_assistant_index: streaming_index.map(|index| index as i64),
            },
        };
        fill_queue(&mut next.run, &self.scheduler);
        drop(queued);
        let _publishing = self
            .publish_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut last = self
            .last_published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = last.as_ref();
        host.fanout()
            .publish_next(&self.session_id, previous, &next, &runtime);
        *last = Some(next);
    }
}

/// Arms the admission markers for one turn and clears them on drop.
///
/// The clear used to be written at the end of `send` only, so any early
/// `?` in between — the admission save is the first candidate — left the
/// runner looking busy behind a turn that never ran: `session.queue` would
/// accept steered messages nothing would drain, and a queued compaction
/// would wait forever.
pub(crate) struct BusyGuard<'a> {
    runner: &'a TurnRunner,
}

impl<'a> BusyGuard<'a> {
    pub(crate) fn arm(runner: &'a TurnRunner, request: &TurnRequest, turn_id: &str) -> Self {
        *runner
            .active_current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(request.clone());
        *runner
            .active_turn_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(turn_id.to_owned());
        Self { runner }
    }
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        *self
            .runner
            .active_current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        *self
            .runner
            .active_turn_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}
