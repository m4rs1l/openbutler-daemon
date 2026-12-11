//! The remaining trigger adapters: at, window, daily, filesystem,
//! memory pressure.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::event::ModifyKind;
use notify::{EventKind, RecursiveMode, Watcher};
use serde_json::{Map, Value, json};

use super::super::describe::parse_local_iso;
use super::super::wall::{next_daily_occurrence, weekday_numbers};
use super::{
    AdapterOutcome, Emit, RETRY_MS, ScheduleRunner, ScheduleStatus, TriggerState, delay_ms, lock,
    now_ms, option_i64, option_str, set_status, to_iso,
};
use crate::state::schedules::ScheduleState;

impl ScheduleRunner {
    /// The one-shot prior-event check shared by `at` and `window`:
    /// delivered/failed reads completed, interrupted retries back to
    /// pending, pending/processing is already scheduled, anything else
    /// (including no prior event) arms fresh.
    fn one_shot_prior(
        &self,
        schedule: &ScheduleState,
        dedupe_key: &str,
    ) -> Result<Option<AdapterOutcome>, String> {
        let writer = Arc::clone(&self.writer);
        let writer = lock(&writer);
        let prior = writer
            .schedule_events(&schedule.id, 25)
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|event| event.dedupe_key == dedupe_key);
        let Some(prior) = prior else {
            return Ok(None);
        };
        match prior.status.as_str() {
            "delivered" | "failed" => Ok(Some(AdapterOutcome {
                stop: Box::new(|| {}),
                state: Some(TriggerState::Completed),
            })),
            "interrupted" => {
                writer
                    .retry_event(&prior.id)
                    .map_err(|error| error.to_string())?;
                Ok(Some(AdapterOutcome {
                    stop: Box::new(|| {}),
                    state: Some(TriggerState::Active),
                }))
            }
            "pending" | "processing" => Ok(Some(AdapterOutcome {
                stop: Box::new(|| {}),
                state: Some(TriggerState::Active),
            })),
            _ => Ok(None),
        }
    }

    pub(super) fn start_at(
        &self,
        schedule: &ScheduleState,
        emit: Emit,
    ) -> Result<AdapterOutcome, String> {
        let due = parse_local_iso(option_str(schedule, "at")).ok_or_else(|| {
            "at must be a server-local ISO timestamp (an explicit offset is converted at creation)."
                .to_owned()
        })?;
        let key = format!("at:{due}");
        let dedupe_key = format!("schedule:{}:{key}", schedule.id);
        if let Some(outcome) = self.one_shot_prior(schedule, &dedupe_key)? {
            return Ok(outcome);
        }
        let id = schedule.id.clone();
        let log = Arc::clone(&self.log);
        let handle = self.runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(delay_ms(due, now_ms()))).await;
                if due > now_ms() {
                    continue;
                }
                let facts = json!({ "scheduledAt": to_iso(due) });
                match emit("schedule.at", facts, &key) {
                    Ok(()) => break,
                    Err(error) => {
                        (log)(format!("Schedule {id}: {error}"));
                        tokio::time::sleep(Duration::from_millis(RETRY_MS as u64)).await;
                    }
                }
            }
        });
        Ok(AdapterOutcome {
            stop: Box::new(move || handle.abort()),
            state: None,
        })
    }

    pub(super) fn start_window(
        &self,
        schedule: &ScheduleState,
        emit: Emit,
    ) -> Result<AdapterOutcome, String> {
        let from = parse_local_iso(option_str(schedule, "from"))
            .ok_or_else(|| "window.from must be a server-local ISO timestamp.".to_owned())?;
        let key = format!("window:{from}");
        let dedupe_key = format!("schedule:{}:{key}", schedule.id);
        if let Some(outcome) = self.one_shot_prior(schedule, &dedupe_key)? {
            return Ok(outcome);
        }
        let id = schedule.id.clone();
        let log = Arc::clone(&self.log);
        let handle = self.runtime.spawn(async move {
            loop {
                if from > now_ms() {
                    tokio::time::sleep(Duration::from_millis(delay_ms(from, now_ms()))).await;
                    continue;
                }
                // Past or present: fire now. A window fully in the past
                // fires immediately as late; the LATE notice is computed
                // at wake time.
                let facts = json!({ "scheduledAt": to_iso(from) });
                match emit("schedule.window", facts, &key) {
                    Ok(()) => break,
                    Err(error) => {
                        (log)(format!("Schedule {id}: {error}"));
                        tokio::time::sleep(Duration::from_millis(RETRY_MS as u64)).await;
                    }
                }
            }
        });
        Ok(AdapterOutcome {
            stop: Box::new(move || handle.abort()),
            state: None,
        })
    }

    // ---------------------------------------------------------------- daily

    pub(super) fn start_daily(
        &self,
        schedule: &ScheduleState,
        emit: Emit,
    ) -> Result<AdapterOutcome, String> {
        let at = option_str(schedule, "at").to_owned();
        let days = weekday_numbers(schedule.trigger.options.get("days"));
        // The source arms synchronously here; an arm failure becomes a
        // transient error status that reload's `active` overwrites.
        let first = match next_daily_occurrence(now_ms(), &at, days.as_deref()) {
            Ok(occurrence) => occurrence,
            Err(message) => {
                set_status(
                    &self.statuses,
                    &schedule.id,
                    ScheduleStatus {
                        id: schedule.id.clone(),
                        state: TriggerState::Error,
                        error: Some(message),
                    },
                );
                return Ok(AdapterOutcome {
                    stop: Box::new(|| {}),
                    state: None,
                });
            }
        };
        let id = schedule.id.clone();
        let log = Arc::clone(&self.log);
        let statuses = Arc::clone(&self.statuses);
        let handle = self.runtime.spawn(async move {
            let mut due = first.at_ms;
            let mut shifted = first.shifted;
            // Each arm recomputes the next occurrence from the wall clock,
            // exactly as the source's `arm()`.
            macro_rules! arm {
                () => {
                    match next_daily_occurrence(now_ms(), &at, days.as_deref()) {
                        Ok(occurrence) => {
                            due = occurrence.at_ms;
                            shifted = occurrence.shifted;
                        }
                        Err(message) => {
                            set_status(
                                &statuses,
                                &id,
                                ScheduleStatus {
                                    id: id.clone(),
                                    state: TriggerState::Error,
                                    error: Some(message),
                                },
                            );
                            return;
                        }
                    }
                };
            }
            loop {
                tokio::time::sleep(Duration::from_millis(delay_ms(due, now_ms()))).await;
                if due > now_ms() {
                    arm!();
                    continue;
                }
                let mut facts = Map::new();
                facts.insert("scheduledAt".to_owned(), Value::String(to_iso(due)));
                if shifted {
                    facts.insert("clockShift".to_owned(), Value::Bool(true));
                }
                match emit(
                    "schedule.daily",
                    Value::Object(facts),
                    &format!("daily:{due}"),
                ) {
                    Ok(()) => arm!(),
                    Err(error) => {
                        (log)(format!("Schedule {id}: {error}"));
                        tokio::time::sleep(Duration::from_millis(RETRY_MS as u64)).await;
                    }
                }
            }
        });
        Ok(AdapterOutcome {
            stop: Box::new(move || handle.abort()),
            state: None,
        })
    }

    // ------------------------------------------------------------ filesystem

    pub(super) fn start_filesystem(
        &self,
        schedule: &ScheduleState,
        emit: Emit,
    ) -> Result<AdapterOutcome, String> {
        let raw = option_str(schedule, "path");
        let path = std::fs::canonicalize(raw).map_err(|error| error.to_string())?;
        let is_directory = std::fs::metadata(&path)
            .map_err(|error| error.to_string())?
            .is_dir();
        // `recursive !== false`: absent or any non-false value watches a
        // directory recursively (validation keeps it boolean).
        let recursive =
            is_directory && schedule.trigger.options.get("recursive") != Some(&Value::Bool(false));
        let debounce_ms = option_i64(schedule, "debounceSeconds").unwrap_or(5) * 1000;

        let changes: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let overflow = Arc::new(AtomicBool::new(false));
        let signal = Arc::new(tokio::sync::Notify::new());
        let statuses = Arc::clone(&self.statuses);
        let log = Arc::clone(&self.log);
        let watcher_id = schedule.id.clone();

        let mut watcher = notify::recommended_watcher({
            let changes = Arc::clone(&changes);
            let overflow = Arc::clone(&overflow);
            let signal = Arc::clone(&signal);
            let statuses = Arc::clone(&statuses);
            let log = Arc::clone(&log);
            let watcher_id = watcher_id.clone();
            move |result: Result<notify::Event, notify::Error>| match result {
                Ok(event) => {
                    let name = match event.kind {
                        EventKind::Create(_)
                        | EventKind::Remove(_)
                        | EventKind::Modify(ModifyKind::Name(_)) => "rename",
                        _ => "change",
                    };
                    {
                        let mut list = lock(&changes);
                        for changed in &event.paths {
                            let path = changed.to_string_lossy().into_owned();
                            let position = list.iter().position(|(seen, _)| *seen == path);
                            match position {
                                Some(index) => list[index].1 = name.to_owned(),
                                None if list.len() < 100 => {
                                    list.push((path, name.to_owned()));
                                }
                                None => overflow.store(true, Ordering::SeqCst),
                            }
                        }
                    }
                    signal.notify_one();
                }
                Err(error) => {
                    // The source's `watcher.on('error')`: status + log.
                    let message = error.to_string();
                    set_status(
                        &statuses,
                        &watcher_id,
                        ScheduleStatus {
                            id: watcher_id.clone(),
                            state: TriggerState::Error,
                            error: Some(message.clone()),
                        },
                    );
                    (log)(format!("Schedule {watcher_id}: {message}"));
                }
            }
        })
        .map_err(|error| error.to_string())?;
        watcher
            .watch(
                &path,
                if recursive {
                    RecursiveMode::Recursive
                } else {
                    RecursiveMode::NonRecursive
                },
            )
            .map_err(|error| error.to_string())?;

        let root = path.to_string_lossy().into_owned();
        let id = schedule.id.clone();
        let handle = self.runtime.spawn(async move {
            loop {
                if lock(&changes).is_empty() {
                    signal.notified().await;
                }
                if lock(&changes).is_empty() {
                    // A stale permit (the change it announced already
                    // flushed): wait for a real one.
                    continue;
                }
                // One debounce window from the first event — the source's
                // timer is set once, not slid by later changes.
                let deadline =
                    tokio::time::Instant::now() + Duration::from_millis(debounce_ms as u64);
                while tokio::time::timeout_at(deadline, signal.notified())
                    .await
                    .is_ok()
                {}
                let (collected, overflowed) = {
                    let mut list = lock(&changes);
                    let entries: Vec<Value> = list
                        .iter()
                        .map(|(path, name)| json!({ "event": name, "path": path }))
                        .collect();
                    let flag = overflow.swap(false, Ordering::SeqCst);
                    list.clear();
                    (entries, flag)
                };
                if collected.is_empty() {
                    continue;
                }
                let facts = json!({
                    "root": root,
                    "changes": collected,
                    "overflow": overflowed,
                });
                let key = uuid::Uuid::new_v4().to_string();
                if let Err(error) = emit("filesystem.changed", facts, &key) {
                    (log)(format!("Schedule {id}: {error}"));
                }
            }
        });
        Ok(AdapterOutcome {
            stop: Box::new(move || {
                drop(watcher);
                handle.abort();
            }),
            state: None,
        })
    }

    // ------------------------------------------------------- memory_pressure

    pub(super) fn start_memory_pressure(
        &self,
        schedule: &ScheduleState,
        emit: Emit,
    ) -> Result<AdapterOutcome, String> {
        let threshold = option_i64(schedule, "usedPercent")
            .ok_or_else(|| "usedPercent must be an integer between 50 and 99.".to_owned())?;
        let sample_ms = option_i64(schedule, "sampleSeconds").unwrap_or(30) * 1000;
        let duration_ms = option_i64(schedule, "durationSeconds").unwrap_or(60) * 1000;
        let log = Arc::clone(&self.log);
        let mut system = sysinfo::System::new().map_err(|error| error.to_string())?;
        let handle = self.runtime.spawn(async move {
            let mut exceeded_at: Option<i64> = None;
            let mut incident: Option<String> = None;
            loop {
                tokio::time::sleep(Duration::from_millis(sample_ms as u64)).await;
                system.refresh_memory();
                let total_bytes = i64::try_from(system.total_memory()).unwrap_or(0);
                let free_bytes = i64::try_from(system.available_memory()).unwrap_or(0);
                let used_percent = if total_bytes > 0 {
                    (1.0 - (free_bytes as f64 / total_bytes as f64)) * 100.0
                } else {
                    0.0
                };
                if used_percent >= threshold as f64 {
                    if exceeded_at.is_none() {
                        exceeded_at = Some(now_ms());
                    }
                    if incident.is_none()
                        && now_ms() - exceeded_at.unwrap_or_default() >= duration_ms
                    {
                        let key = uuid::Uuid::new_v4().to_string();
                        let facts = json!({
                            "totalBytes": total_bytes,
                            "freeBytes": free_bytes,
                            "usedPercent": used_percent,
                            "threshold": threshold,
                        });
                        if let Err(error) = emit("system.memory_pressure", facts, &key) {
                            (log)(error);
                        }
                        incident = Some(key);
                    }
                } else if used_percent < (threshold - 5) as f64 {
                    exceeded_at = None;
                    if let Some(recovered) = incident.take() {
                        let facts = json!({
                            "totalBytes": total_bytes,
                            "freeBytes": free_bytes,
                            "usedPercent": used_percent,
                            "threshold": threshold,
                        });
                        if let Err(error) = emit(
                            "system.memory_recovered",
                            facts,
                            &format!("{recovered}:recovered"),
                        ) {
                            (log)(error);
                        }
                    }
                }
            }
        });
        Ok(AdapterOutcome {
            stop: Box::new(move || handle.abort()),
            state: None,
        })
    }
}
