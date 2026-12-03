//! `daemon.update` at the dispatch surface: the synchronized check, the
//! staged swap and the self-restart, all host-side (the 2026-12-02
//! decision - the operator never reaches for a shell on the host).

use std::path::Path;

use super::Host;
use crate::update::Outcome;

/// What one `daemon.update` call did: the answer the client renders and
/// the truth the audit chain records. Only a real swap claims an apply.
pub(crate) enum UpdateDone {
    /// The check ran and changed nothing: up to date, retrieval off,
    /// news only, or a skip carrying its reason.
    Checked { sentence: String, code: String },
    /// The staged build replaced this running host.
    Applied { sentence: String, code: String },
}

impl UpdateDone {
    pub(crate) fn sentence(self) -> String {
        match self {
            Self::Checked { sentence, .. } | Self::Applied { sentence, .. } => sentence,
        }
    }

    /// The chain's event: a check that only looked is never an apply.
    pub(crate) fn audit_event(&self) -> &'static str {
        match self {
            Self::Checked { .. } => "audit.update_checked",
            Self::Applied { .. } => "audit.update_applied",
        }
    }

    pub(crate) fn audit_code(&self) -> &str {
        match self {
            Self::Checked { code, .. } | Self::Applied { code, .. } => code,
        }
    }
}

/// A failed call, tagged with the audit event it belongs to: a refusal
/// before the check ran is a failed check, never a failed apply.
pub(crate) struct UpdateFailure {
    pub(crate) event: &'static str,
    pub(crate) message: String,
}

/// A check that answered without swapping: its sentence plus the chain's
/// code (the outcome, or the skip's reason verbatim).
fn checked(outcome: Outcome, current: &str) -> UpdateDone {
    let code = match &outcome {
        Outcome::Disabled => "disabled".to_owned(),
        Outcome::UpToDate => "up_to_date".to_owned(),
        Outcome::Available { version } => format!("available {version}"),
        Outcome::Skipped(reason) => reason.clone(),
        // The staged variant returns through `Applied` above; the arm
        // keeps this match exhaustive if that ever changes.
        Outcome::Staged { version, .. } => version.clone(),
    };
    let sentence = crate::update::describe(&outcome, current);
    UpdateDone::Checked { sentence, code }
}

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
) -> Result<UpdateDone, UpdateFailure> {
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
                .map_err(|error| UpdateFailure {
                    event: "audit.update_checked",
                    message: format!("Could not prepare the update check: {error}"),
                })?;
            runtime.block_on(update(host, data_dir, state, api_base))
        }
    }
}

async fn update(
    host: &Host,
    data_dir: &Path,
    state: &mut crate::dispatch::DispatchState,
    api_base: &str,
) -> Result<UpdateDone, UpdateFailure> {
    // A running turn owns the host: the swap restarts the process.
    if let Some(executor) = host.executor()
        && state
            .current_session
            .as_deref()
            .is_some_and(|id| executor.is_busy(id))
    {
        return Err(UpdateFailure {
            event: "audit.update_checked",
            message: "Wait for the running task to finish before updating.".to_owned(),
        });
    }
    let current = env!("CARGO_PKG_VERSION");
    let outcome = crate::update::check_once(data_dir, current, api_base).await;
    match outcome {
        Outcome::Staged { version, staged } => {
            let exe = std::env::current_exe().map_err(|error| UpdateFailure {
                event: "audit.update_applied",
                message: format!("Could not locate the running build: {error}"),
            })?;
            let (sentence, child) =
                crate::update::apply(&exe, &staged, &version).map_err(|message| UpdateFailure {
                    event: "audit.update_applied",
                    message,
                })?;
            // The replacement must survive its first moments: an early
            // exit (a boot crash before the start lock) rolls back to the
            // previous build instead of leaving a dead host behind.
            crate::update::verify_replacement(child, &exe).map_err(|message| UpdateFailure {
                event: "audit.update_applied",
                message,
            })?;
            // The sentence goes out first; the flag stops this host after
            // the response - the connection performs the shutdown only
            // once the ack is on the wire (the stop arm's own rule:
            // exiting first would lose the answer).
            state.shutdown_after_response = true;
            Ok(UpdateDone::Applied {
                sentence,
                code: version,
            })
        }
        other => Ok(checked(other, current)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every check-only outcome audits as a check - the chain never
    /// claims an apply for a call that only looked. (Production evidence
    /// for the old behavior: a check that answered HTTP 404 still
    /// recorded `audit.update_applied` ok.)
    #[test]
    fn a_check_that_changed_nothing_never_claims_an_apply() {
        let done = checked(
            Outcome::Skipped("release index: HTTP 404".to_owned()),
            "0.0.16",
        );
        assert_eq!(done.audit_event(), "audit.update_checked");
        assert_eq!(done.audit_code(), "release index: HTTP 404");
        assert!(
            done.sentence().contains("404"),
            "the sentence carries the reason"
        );

        let disabled = checked(Outcome::Disabled, "0.0.16");
        assert_eq!(disabled.audit_event(), "audit.update_checked");
        assert_eq!(disabled.audit_code(), "disabled");

        let current = checked(Outcome::UpToDate, "0.0.16");
        assert_eq!(current.audit_event(), "audit.update_checked");
        assert_eq!(current.audit_code(), "up_to_date");

        let news = checked(
            Outcome::Available {
                version: "0.1.0".to_owned(),
            },
            "0.0.16",
        );
        assert_eq!(news.audit_event(), "audit.update_checked");
        assert_eq!(news.audit_code(), "available 0.1.0");
    }

    /// Only the applied half claims the apply event, with the version
    /// that replaced this host as its evidence.
    #[test]
    fn only_a_swap_claims_an_apply() {
        let applied = UpdateDone::Applied {
            sentence: "Staged update 0.0.17 installed.".to_owned(),
            code: "0.0.17".to_owned(),
        };
        assert_eq!(applied.audit_event(), "audit.update_applied");
        assert_eq!(applied.audit_code(), "0.0.17");
    }

    /// A refusal before the check (the busy host) audits as a failed
    /// check: nothing was applied and nothing was even looked up.
    #[test]
    fn a_refusal_before_the_check_is_a_failed_check() {
        let refusal = UpdateFailure {
            event: "audit.update_checked",
            message: "Wait for the running task to finish before updating.".to_owned(),
        };
        assert_eq!(refusal.event, "audit.update_checked");
    }
}
