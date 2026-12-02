//! `daemon.update` at the dispatch surface: the synchronized check, the
//! staged swap and the self-restart, all host-side (the 2026-12-02
//! decision - the operator never reaches for a shell on the host).

use std::path::Path;

use super::Host;
use crate::update::Outcome;

/// One call: check GitHub now, stage if a patch is newer, apply the
/// staged build to this running host, then answer and step aside for the
/// replacement (which waits on the start lock until this process exits).
/// Every non-staged outcome answers with its sentence and changes nothing.
///
/// The router is synchronous by design; the check is a bounded network
/// wait (the release index within the request timeout), so it runs on a
/// dedicated blocking slot instead of forcing every arm async.
pub(super) fn update_blocking(
    host: &Host,
    data_dir: &Path,
    state: &mut crate::dispatch::DispatchState,
    api_base: &str,
) -> Result<String, String> {
    match tokio::runtime::Handle::try_current() {
        // The serving runtime (multi-thread): park this thread for the
        // bounded check instead of forcing every arm async.
        Ok(handle) => {
            tokio::task::block_in_place(|| handle.block_on(update(host, data_dir, state, api_base)))
        }
        // Synchronous callers (the routing test): a private runtime runs
        // the same future - no reactor leaks into the caller's thread.
        Err(_) => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("Could not prepare the update check: {error}"))?;
            runtime.block_on(update(host, data_dir, state, api_base))
        }
    }
}

async fn update(
    host: &Host,
    data_dir: &Path,
    state: &mut crate::dispatch::DispatchState,
    api_base: &str,
) -> Result<String, String> {
    // A running turn owns the host: the swap restarts the process.
    if let Some(executor) = host.executor()
        && state
            .current_session
            .as_deref()
            .is_some_and(|id| executor.is_busy(id))
    {
        return Err("Wait for the running task to finish before updating.".to_owned());
    }
    let current = env!("CARGO_PKG_VERSION");
    let outcome = crate::update::check_once(data_dir, current, api_base).await;
    match outcome {
        Outcome::Staged { version, staged } => {
            let exe = std::env::current_exe()
                .map_err(|error| format!("Could not locate the running build: {error}"))?;
            let (sentence, child) = crate::update::apply(&exe, &staged, &version)?;
            // The replacement must survive its first moments: an early
            // exit (a boot crash before the start lock) rolls back to the
            // previous build instead of leaving a dead host behind.
            crate::update::verify_replacement(child, &exe)?;
            // The sentence goes out first; the flag stops this host after
            // the response - the connection performs the shutdown only
            // once the ack is on the wire (the stop arm's own rule:
            // exiting first would lose the answer).
            state.shutdown_after_response = true;
            Ok(sentence)
        }
        other => Ok(crate::update::describe(&other, current)),
    }
}
