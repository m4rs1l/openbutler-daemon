use super::*;

impl TurnRunner {
    /// The outcome arms shared by both paths (source identical at
    /// L2818 and L2374): compacted swaps, impossible refuses as data,
    /// skipped stays silent.
    pub(super) async fn settle_outcome(&self, outcome: CompactOutcome, ctx: SettleContext<'_>) {
        let SettleContext {
            row_turn,
            notice_turn,
            provider_id,
            model_id,
            busy,
            stream,
        } = ctx;
        match outcome {
            CompactOutcome::Compacted { result } => {
                let mut state = self.state.lock().await;
                stream.finish_reasoning(&mut state);
                apply_compaction(&mut state, &result, row_turn);
                let _ = self.save(&mut state);
                self.publish_now(&state, notice_turn, None, busy);
            }
            CompactOutcome::Impossible {
                reason,
                window,
                estimated_tokens,
                shortfall_tokens,
                cause,
            } => {
                let mut state = self.state.lock().await;
                stream.finish_reasoning(&mut state);
                fail_running_compaction(&mut state);
                let notice = refusal_notice(
                    reason,
                    window,
                    estimated_tokens,
                    shortfall_tokens,
                    cause.as_deref(),
                    provider_id,
                    model_id,
                );
                push_scoped_notice(
                    &mut state,
                    notice_turn,
                    &notice,
                    Some(NoticeTone::Warn),
                    Some(&format!("compaction:{}", reason.as_str())),
                );
                let _ = self.save(&mut state);
                self.publish_now(&state, notice_turn, None, busy);
            }
            CompactOutcome::Skipped { .. } => {
                // The guards return before `on_start` (an automatic
                // boundary below its threshold lands here): no row, no
                // notice — the source falls through silently too.
            }
        }
    }

    /// The failure arm shared by both paths: the row (if any) fails
    /// in place and the caller's text lands as a notice.
    pub(super) async fn fail_compaction(
        &self,
        notice_turn: Option<&str>,
        text: String,
        tone: NoticeTone,
        busy: bool,
        stream: &CompactionStream,
    ) {
        let mut state = self.state.lock().await;
        stream.finish_reasoning(&mut state);
        fail_running_compaction(&mut state);
        push_scoped_notice(&mut state, notice_turn, &text, Some(tone), None);
        let _ = self.save(&mut state);
        self.publish_now(&state, notice_turn, None, busy);
    }
}

/// The turn the transcript ends in (source `lastTranscriptTurnId`,
/// L1996): the last user entry's id, whatever it is.
pub(super) fn last_transcript_turn(state: &SessionState) -> Option<String> {
    state
        .record
        .entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            SessionEntry::User { meta, .. } => Some(meta.turn_id.clone()),
            _ => None,
        })
        .flatten()
}

/// The rewrite: archive once, swap the conversation, kill the measured
/// prefix, and settle the row in place (source `applyCompaction`,
/// L2849-2883).
pub(super) fn apply_compaction(
    state: &mut SessionState,
    result: &CompactionResult,
    compaction_turn: Option<String>,
) {
    if state.record.conversation_archive.is_none() {
        state.record.conversation_archive = Some(state.record.conversation.clone());
    }
    state.record.conversation = result.messages.clone();
    state.record.meta.context_tokens = None;
    state.record.meta.context_estimate_tokens = None;
    // One event that changed state: the running row is replaced, not
    // followed by an unrelated notice (L2874-2881).
    let finished = SessionEntry::Compaction {
        meta: SessionEntryMeta {
            // No `at`: the replacement keeps the running row's origin
            // (source `replaceEntry`).
            at: None,
            turn_id: compaction_turn,
            ..SessionEntryMeta::default()
        },
        status: CompactionStatus::Done,
        before_tokens: Some(result.before_tokens),
        after_tokens: Some(result.after_tokens),
        duration_ms: None,
    };
    settle_running_compaction(state, finished);
}

/// The running row becomes `failed` in place, keeping its start size;
/// a later attempt appends its own row (source `failRunningCompaction`,
/// L1011-1022).
pub(super) fn fail_running_compaction(state: &mut SessionState) {
    let Some(index) = state.record.entries.iter().rposition(|entry| {
        matches!(
            entry,
            SessionEntry::Compaction {
                status: CompactionStatus::Running,
                ..
            }
        )
    }) else {
        return;
    };
    let (at, turn_id, before_tokens) = match &state.record.entries[index] {
        SessionEntry::Compaction {
            meta,
            before_tokens,
            ..
        } => (meta.at, meta.turn_id.clone(), *before_tokens),
        _ => unreachable!("rposition matched a compaction row"),
    };
    state.record.entries[index] = SessionEntry::Compaction {
        meta: SessionEntryMeta {
            at,
            turn_id,
            ..SessionEntryMeta::default()
        },
        status: CompactionStatus::Failed,
        before_tokens,
        after_tokens: None,
        duration_ms: None,
    };
    state.dirty = true;
}

/// Replace the last running row in place, keeping its origin (`at` and
/// `turnId` follow the previous row when the next shape lacks them —
/// source `replaceEntry`, L754-764); with no running row the finished
/// shape appends (source's `else addEntry`).
pub(super) fn settle_running_compaction(state: &mut SessionState, mut next: SessionEntry) {
    let Some(index) = state.record.entries.iter().rposition(|entry| {
        matches!(
            entry,
            SessionEntry::Compaction {
                status: CompactionStatus::Running,
                ..
            }
        )
    }) else {
        state.record.entries.push(next);
        state.dirty = true;
        return;
    };
    if let SessionEntry::Compaction { meta: previous, .. } = &state.record.entries[index] {
        let (previous_at, previous_turn) = (previous.at, previous.turn_id.clone());
        if let SessionEntry::Compaction { meta, .. } = &mut next {
            if meta.at.is_none() {
                meta.at = previous_at;
            }
            if meta.turn_id.is_none() {
                meta.turn_id = previous_turn;
            }
        }
    }
    state.record.entries[index] = next;
    state.dirty = true;
}

/// An actionable transcript line for a refusal — numbers and the exact
/// fix, never a dead end (source `compactionRefusalNotice`, L1024-1037).
/// A `null` window renders as JS template it: `null`, not `None`.
pub(super) fn refusal_notice(
    reason: ImpossibleReason,
    window: Option<i64>,
    estimated_tokens: i64,
    shortfall_tokens: i64,
    cause: Option<&str>,
    provider_id: &str,
    model_id: &str,
) -> String {
    if reason == ImpossibleReason::NoReduction {
        return "Compaction was skipped: the checkpoint would not shrink the active context, so it was not applied. The turn continues with the original context.".to_owned();
    }
    let window_display = window
        .map(|value| value.to_string())
        .unwrap_or_else(|| "null".to_owned());
    let mut notice = format!(
        "Compaction does not fit the budget: the conversation needs about {estimated_tokens} tokens but the configured window is {window_display} tokens, so the summarization request itself would overflow by {shortfall_tokens} tokens. "
    );
    notice.push_str("Raise providers.");
    notice.push_str(provider_id);
    notice.push_str(".modelSpecs.");
    notice.push_str(model_id);
    notice.push_str(
        ".context in settings above the conversation size, or remove it to use the catalog value, or start a new chat with /new. ",
    );
    if let Some(cause) = cause {
        notice.push_str(&format!(
            "The sliced fallback tried first and stopped: {cause}. "
        ));
    }
    notice.push_str("The turn continues with the original context.");
    notice
}
