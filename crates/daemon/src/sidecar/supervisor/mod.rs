//! The supervisor: idle sleep between calls.
//!
//! States: `Ready` while work may be admitted, `Dead` after a kill or
//! crash. The idle clock measures time since the last admission, spawn
//! or call release: when it passes `idle_kill` with zero calls in
//! flight, the child unloads — the next call spawns a replacement.
//! An in-flight call is never idle-killed: the idle clock governs the
//! gaps between calls, while each call's own stream-silence windows
//! (see `route::watch_events`) govern the call itself. The clocks are
//! separate and only inform each other: the supervisor reads the
//! in-flight count, the per-call watchdog reads route events.
//!
//! The kill is an *unload*, not a death: the door handle keeps working,
//! and the next call spawns a replacement child. A supervisor only ever
//! watches the generation it was started for.

use std::time::Duration;

use tokio::sync::watch;

use super::{SidecarDoor, now_ms};

/// What the door currently is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// The door process's lifecycle state (ready/dead).
pub enum DoorState {
    Ready,
    Dead,
}

/// How often the supervisor looks at the clocks. Timers are sampled, not
/// exact; 50ms keeps the state machine cheap and the tests honest.
const TICK: Duration = Duration::from_millis(50);

pub(crate) async fn run(door: SidecarDoor, mut state: watch::Receiver<DoorState>, generation: u64) {
    let idle_ms = u64::try_from(door.inner.config.idle_kill.as_millis()).unwrap_or(u64::MAX);

    loop {
        if !door.is_current(generation) {
            return; // this child is gone; its successor owns the door
        }
        tokio::select! {
            changed = state.changed() => {
                if changed.is_err() {
                    return; // the door handle is gone
                }
                if *state.borrow() == DoorState::Dead || !door.is_current(generation) {
                    return;
                }
                continue;
            }
            _ = tokio::time::sleep(TICK) => {}
        }
        if !door.is_current(generation) || *state.borrow() == DoorState::Dead {
            return;
        }

        let now = now_ms();
        let last = door
            .inner
            .last_used_ms
            .load(std::sync::atomic::Ordering::Acquire);
        if now.saturating_sub(last) < idle_ms {
            continue; // not idle yet
        }
        // Idle means between calls: a call in flight is work, however
        // long its provider stays silent (its own silence windows
        // bound it). Only an empty door unloads.
        let inflight = door
            .inner
            .inflight
            .load(std::sync::atomic::Ordering::Acquire);
        if inflight == 0 {
            door.kill_child().await;
            return;
        }
    }
}
