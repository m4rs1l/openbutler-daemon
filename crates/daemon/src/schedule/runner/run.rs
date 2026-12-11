//! Reload closure and the interval adapter.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::super::runtime::{read_trigger_due, trigger_state_key};
use super::{
    AdapterOutcome, Emit, ScheduleRunner, ScheduleState, delay_ms, lock, now_ms, option_i64, to_iso,
};
use crate::ledger::EventInput;

impl ScheduleRunner {
    /// The source's reload closure: source/dedupeKey/workspaceRoot/payload
    /// around whatever `kind`/`facts`/`key` the adapter supplies.
    pub(super) fn emit_for(&self, schedule: &ScheduleState) -> Emit {
        let publish = Arc::clone(&self.publish);
        let id = schedule.id.clone();
        let adapter = schedule.trigger.adapter.clone();
        let workspace_root = schedule.workspace_root.clone();
        Arc::new(move |kind: &str, facts: Value, key: &str| {
            publish(EventInput {
                source: format!("schedule:{adapter}"),
                kind: kind.to_owned(),
                dedupe_key: format!("schedule:{id}:{key}"),
                workspace_root: Some(workspace_root.clone()),
                occurred_at: None,
                payload: json!({ "scheduleId": id, "facts": facts }),
            })
        })
    }

    // ------------------------------------------------------------- interval

    pub(super) fn start_interval(
        &self,
        schedule: &ScheduleState,
        emit: Emit,
    ) -> Result<AdapterOutcome, String> {
        let seconds = option_i64(schedule, "everySeconds")
            .ok_or_else(|| "everySeconds must be an integer between 10 and 31536000.".to_owned())?;
        let state_key = trigger_state_key(schedule, "due");
        let writer = Arc::clone(&self.writer);
        let stored = {
            let writer = lock(&writer);
            read_trigger_due(schedule, |key| writer.state_get(key).ok().flatten())
        };
        let mut due = stored.unwrap_or_else(|| now_ms() + seconds * 1000);
        lock(&writer)
            .set_state(&state_key, &due.to_string())
            .map_err(|error| error.to_string())?;

        let id = schedule.id.clone();
        let log = Arc::clone(&self.log);
        let handle = self.runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(delay_ms(due, now_ms()))).await;
                if due > now_ms() {
                    continue;
                }
                let facts = json!({ "scheduledAt": to_iso(due) });
                match emit("schedule.interval", facts, &due.to_string()) {
                    Ok(()) => {
                        // Missed intervals coalesce into one wakeup after a
                        // restart: the next due is computed from now.
                        due = now_ms() + seconds * 1000;
                        if let Err(error) = lock(&writer).set_state(&state_key, &due.to_string()) {
                            (log)(format!("Schedule {id}: {error}"));
                            due = now_ms() + seconds.min(30) * 1000;
                        }
                    }
                    Err(error) => {
                        (log)(format!("Schedule {id}: {error}"));
                        due = now_ms() + seconds.min(30) * 1000;
                    }
                }
            }
        });
        Ok(AdapterOutcome {
            stop: Box::new(move || handle.abort()),
            state: None,
        })
    }

    // ----------------------------------------------------------- at / window
}
