use super::*;

impl TurnRunner {
    /// The row hook shared by both paths: the row lands from the
    /// engine's `on_start` (after the budget arithmetic), naming the
    /// turn; the recovery notice rides beside it.
    pub(super) fn on_start_hook(
        &self,
        row_turn: Option<String>,
        notice_turn: Option<String>,
        before: Option<i64>,
        recovery: bool,
    ) -> impl Fn() + Send + Sync + '_ {
        move || {
            // Sync hook over the async state lock: both callers have
            // released the guard before the engine runs, so the lock
            // is free by construction; `try_lock` keeps the hook sync
            // (a tokio guard cannot be taken here) and a contended
            // lock degrades to the settle path appending its own row
            // (source `else addEntry`).
            let Ok(mut state) = self.state.try_lock() else {
                return;
            };
            state.record.entries.push(SessionEntry::Compaction {
                meta: SessionEntryMeta {
                    at: Some(Utc::now().timestamp_millis()),
                    turn_id: row_turn.clone(),
                    ..SessionEntryMeta::default()
                },
                status: CompactionStatus::Running,
                before_tokens: before,
                after_tokens: None,
                duration_ms: None,
            });
            if recovery {
                push_scoped_notice(
                    &mut state,
                    notice_turn.as_deref(),
                    RECOVERY_NOTICE,
                    None,
                    None,
                );
            }
            state.dirty = true;
            let _ = self.save(&mut state);
            self.publish_now(&state, notice_turn.as_deref(), None, true);
        }
    }

    /// The streamed-text hook: one entry grows with the compaction
    /// provenance while the engine streams (source
    /// `queueStreamDelta('assistant', …, 'compaction')` — the empty
    /// guard and the per-delta publish included).
    pub(super) fn stream_text_hook<'a>(
        &'a self,
        stream: &'a CompactionStream,
        entry_turn: &'a Option<String>,
    ) -> impl Fn(&str) + Send + Sync + 'a {
        move |delta: &str| {
            if delta.is_empty() {
                return;
            }
            let Ok(mut state) = self.state.try_lock() else {
                return;
            };
            let mut index = stream
                .assistant
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            grow_compaction_text(&mut state, &mut index, delta, entry_turn.as_deref());
            let live = *index;
            drop(index);
            self.publish_now(&state, entry_turn.as_deref(), live, true);
        }
    }

    /// The streamed-thought hook (source
    /// `queueStreamDelta('reasoning', …, 'compaction')`), spliced
    /// before the streamed assistant entry.
    pub(super) fn stream_reasoning_hook<'a>(
        &'a self,
        stream: &'a CompactionStream,
        entry_turn: &'a Option<String>,
    ) -> impl Fn(&str) + Send + Sync + 'a {
        move |delta: &str| {
            if delta.is_empty() {
                return;
            }
            let Ok(mut state) = self.state.try_lock() else {
                return;
            };
            let mut reasoning = stream
                .reasoning
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut started = stream
                .reasoning_started_at
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut assistant = stream
                .assistant
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            grow_reasoning(
                &mut state,
                &mut reasoning,
                &mut started,
                &mut assistant,
                delta,
                entry_turn.as_deref(),
                Some(EntryInternal::Compaction),
            );
            let live = *assistant;
            drop(reasoning);
            drop(started);
            drop(assistant);
            self.publish_now(&state, entry_turn.as_deref(), live, true);
        }
    }
}
