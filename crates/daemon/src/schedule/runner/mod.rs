//! `ScheduleRunner` — trigger lifetimes (`tools/schedule.ts` L69-415,
//! read 2026-11-18). Schedules, instructions, and model runs remain owned
//! by the host; this type owns only timers, statuses, and the emit that
//! publishes observed events.
//!
//! Deliberate divergences:
//! - The source's adapter registry (`Map` of starters) is a `match` over
//!   the same closed set — `validateScheduleTrigger` guarantees the name
//!   before dispatch.
//! - Timers are tokio tasks stopped by abort (`clearTimeout`'s role); a
//!   synchronous emit cannot interleave with stop the way an awaited one
//!   could, so a due-state write may land after `stop()` in a window the
//!   source excludes. The value is rewritten on the next reload.
//! - A start-time arm failure in `daily` becomes a transient error status
//!   that reload's `active` overwrites — exactly the source's ordering;
//!   an in-task re-arm failure sticks as the error (the source does the
//!   same).
//! - Filesystem event names map Node's `rename`/`change` split onto
//!   notify's kinds: Create/Remove/Rename -> `rename`, everything else
//!   -> `change`. OS error texts come from Rust, not Node's ENOENT shape.
//! - `sysinfo`'s system-wide physical pair stands in for the source's
//!   `os.totalmem`/`os.freemem` (a per-process crate would measure the
//!   daemon, not the machine); when refresh yields nothing the sample is
//!   0 (no pressure), which the source's `totalBytes > 0` branch also does.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::Value;

use crate::dispatch::schedule::validate_schedule_trigger;
use crate::ledger::{EventInput, LedgerWriter};
use crate::state::schedules::ScheduleState;

mod adapters;
mod run;

/// `setTimeout`'s 32-bit ceiling (the source clamps every arm to it).
const MAX_TIMER_MS: i64 = 2_147_483_647;
/// One-shot adapters retry a failed emit after this delay.
const RETRY_MS: i64 = 30_000;
/// `shutdown` gives a pending reload this long before refusing
/// (`withDeadline(..., 10_000, 'Schedule reload')`).
const RELOAD_DEADLINE_MS: u64 = 10_000;

/// A published event lands wherever the host's `receiveEvent` takes it;
/// the default wiring (with the pump) is the ledger's `insertEvent`.
pub type Publish = Arc<dyn Fn(EventInput) -> Result<(), String> + Send + Sync>;
/// The source's `options.log` — a message in, nothing out.
pub type Log = Arc<dyn Fn(String) + Send + Sync>;
/// One schedule's emit: `kind`, `facts`, dedupe `key` — the wrapper adds
/// source/dedupeKey/workspaceRoot/payload exactly as the source's reload
/// closure does.
type Emit = Arc<dyn Fn(&str, Value, &str) -> Result<(), String> + Send + Sync>;

/// `ScheduleStatus` — one entry per schedule after a reload.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
/// One adapter's state as `list` reports it.
pub struct ScheduleStatus {
    pub id: String,
    pub state: TriggerState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `ScheduleStatus['state']`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
/// What the adapter knows about its next firing.
pub enum TriggerState {
    Active,
    Disabled,
    Completed,
    Error,
}

/// What one adapter start returns: its stop handle and an optional
/// initial state (reload defaults it to `active`).
struct AdapterOutcome {
    stop: Box<dyn FnOnce() + Send>,
    state: Option<TriggerState>,
}

/// Owns trigger lifetimes. One per host; `reload` is serialized.
pub struct ScheduleRunner {
    writer: Arc<Mutex<LedgerWriter>>,
    publish: Publish,
    log: Log,
    stops: Mutex<HashMap<String, Box<dyn FnOnce() + Send>>>,
    statuses: Arc<Mutex<Vec<ScheduleStatus>>>,
    /// Reload serialization (the source's promise chain). Sync — the
    /// reload body never awaits, and dispatch is a sync surface.
    reload_lock: Mutex<()>,
    shutting_down: AtomicBool,
    /// The runtime that owns every adapter task. Captured at construction
    /// (boot or a test), so a sync `reload` can spawn from any thread.
    runtime: tokio::runtime::Handle,
}

/// Epoch milliseconds — the daemon-wide clock, re-exported so the trigger
/// code below reads one name.
pub(crate) use crate::ledger::now_ms;

/// `new Date(ms).toISOString()` — UTC with milliseconds.
fn to_iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| "Invalid Date".to_owned())
}

/// The source's arm delay: `Math.min(2_147_483_647, Math.max(0, due - now))`.
fn delay_ms(target: i64, now: i64) -> u64 {
    target.saturating_sub(now).clamp(0, MAX_TIMER_MS) as u64
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Map-set semantics for statuses: replace in place, keep the position.
fn set_status(statuses: &Mutex<Vec<ScheduleStatus>>, id: &str, status: ScheduleStatus) {
    let mut list = lock(statuses);
    match list.iter_mut().find(|entry| entry.id == id) {
        Some(slot) => *slot = status,
        None => list.push(status),
    }
}

fn option_i64(schedule: &ScheduleState, key: &str) -> Option<i64> {
    schedule.trigger.options.get(key).and_then(Value::as_i64)
}

/// The stored option as a string (validation guarantees the shape for
/// every adapter that reads one; a missing key reads `""` and fails in
/// the parser instead).
fn option_str<'a>(schedule: &'a ScheduleState, key: &str) -> &'a str {
    schedule
        .trigger
        .options
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
}

impl ScheduleRunner {
    /// Builds a runner over the host writer with injected publish/log.
    pub fn new(writer: Arc<Mutex<LedgerWriter>>, publish: Publish, log: Log) -> Self {
        ScheduleRunner {
            writer,
            publish,
            log,
            stops: Mutex::new(HashMap::new()),
            statuses: Arc::new(Mutex::new(Vec::new())),
            reload_lock: Mutex::new(()),
            shutting_down: AtomicBool::new(false),
            runtime: tokio::runtime::Handle::current(),
        }
    }

    /// The source's serialized `reload`: close every previous trigger,
    /// then (re)start each schedule — disabled reads `disabled`, an
    /// invalid trigger or a failing start reads `error` with a log line.
    /// Never rejects; per-schedule failures are statuses, not errors.
    pub fn reload(&self, schedules: Vec<ScheduleState>) {
        let _queued = self
            .reload_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        self.close();
        for schedule in schedules {
            let id = schedule.id.clone();
            if !schedule.enabled {
                set_status(
                    &self.statuses,
                    &id,
                    ScheduleStatus {
                        id: id.clone(),
                        state: TriggerState::Disabled,
                        error: None,
                    },
                );
                continue;
            }
            if let Err(message) = validate_schedule_trigger(&schedule.trigger) {
                set_status(
                    &self.statuses,
                    &id,
                    ScheduleStatus {
                        id: id.clone(),
                        state: TriggerState::Error,
                        error: Some(message.clone()),
                    },
                );
                (self.log)(format!("Schedule {id}: {message}"));
                continue;
            }
            let emit = self.emit_for(&schedule);
            let started: Result<AdapterOutcome, String> = match schedule.trigger.adapter.as_str() {
                "manual" => Ok(AdapterOutcome {
                    stop: Box::new(|| {}),
                    state: None,
                }),
                "interval" => self.start_interval(&schedule, emit),
                "at" => self.start_at(&schedule, emit),
                "window" => self.start_window(&schedule, emit),
                "daily" => self.start_daily(&schedule, emit),
                "filesystem" => self.start_filesystem(&schedule, emit),
                _ => self.start_memory_pressure(&schedule, emit),
            };
            match started {
                Ok(outcome) => {
                    lock(&self.stops).insert(id.clone(), outcome.stop);
                    let status = ScheduleStatus {
                        id: id.clone(),
                        state: outcome.state.unwrap_or(TriggerState::Active),
                        error: None,
                    };
                    set_status(&self.statuses, &id, status);
                }
                Err(message) => {
                    set_status(
                        &self.statuses,
                        &id,
                        ScheduleStatus {
                            id: id.clone(),
                            state: TriggerState::Error,
                            error: Some(message.clone()),
                        },
                    );
                    (self.log)(format!("Schedule {id}: {message}"));
                }
            }
        }
    }

    /// The stored schedules' adapter states (reload order preserved).
    pub fn list_statuses(&self) -> Vec<ScheduleStatus> {
        lock(&self.statuses).clone()
    }

    /// Stop every trigger and forget the statuses (the source's `close`).
    pub fn close(&self) {
        let stops = std::mem::take(&mut *lock(&self.stops));
        for (_, stop) in stops {
            stop();
        }
        lock(&self.statuses).clear();
    }

    /// Mark shutdown and wait for a reload already in flight, up to the
    /// source's 10-second deadline. On timeout the error surfaces and
    /// `close` does NOT run — exactly `withDeadline` + `shutdown`. The
    /// reload body never awaits, so a stuck lock here means a panic or a
    /// wedged thread; polling with the deadline mirrors the race.
    pub fn shutdown(&self) -> Result<(), String> {
        self.shutting_down.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_millis(RELOAD_DEADLINE_MS);
        loop {
            match self.reload_lock.try_lock() {
                Ok(_pending) => {
                    self.close();
                    return Ok(());
                }
                Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                    drop(poisoned.into_inner());
                    self.close();
                    return Ok(());
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(format!(
                            "Schedule reload did not finish within {RELOAD_DEADLINE_MS} ms."
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
}
