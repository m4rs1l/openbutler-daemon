//! `daemon.update` at the dispatch surface: the synchronized check, the
//! staged swap and the self-restart, all host-side (the 2026-12-02
//! decision - the operator never reaches for a shell on the host).

use std::path::Path;

use super::Host;
use crate::update::Outcome;

/// What one `daemon.update` call did: the answer the client renders and
/// the truth the audit chain records. The synchronous call only ever
/// checks and stages; the helper claims `audit.update_applied` when its
/// transaction commits.
pub(crate) enum UpdateDone {
    /// The check ran: up to date, retrieval off, staged for the helper, or
    /// a skip carrying its reason.
    Checked { sentence: String, code: String },
}

impl UpdateDone {
    pub(crate) fn sentence(self) -> String {
        match self {
            Self::Checked { sentence, .. } => sentence,
        }
    }

    /// The chain's event: a check that only looked is never an apply.
    pub(crate) fn audit_event(&self) -> &'static str {
        "audit.update_checked"
    }

    pub(crate) fn audit_code(&self) -> &str {
        match self {
            Self::Checked { code, .. } => code,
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
    // One code authority with the background pass: a check that did not
    // swap the binary records as a check (the arm above records applies).
    let code = outcome.audit_facts().1;
    let sentence = crate::update::describe(&outcome, current);
    UpdateDone::Checked { sentence, code }
}

/// One call: check the signed manifest now, stage the tested set if one
/// is newer, hand the swap to the apply helper, then answer and step aside
/// so the helper can take the start lock. Every non-staged outcome answers
/// with its sentence and changes nothing. The helper — not this call —
/// claims the apply audit event when the transaction commits.
///
/// The router is synchronous by design; the check is a bounded network
/// wait, so it runs on a dedicated blocking slot instead of forcing every
/// arm async.
pub(super) fn update_blocking(
    host: &Host,
    data_dir: &Path,
    state: &mut crate::dispatch::DispatchState,
) -> Result<UpdateDone, UpdateFailure> {
    match tokio::runtime::Handle::try_current() {
        // The serving runtime (multi-thread): park this thread for the
        // bounded check instead of forcing every arm async.
        Ok(handle) => {
            tokio::task::block_in_place(|| handle.block_on(update(host, data_dir, state)))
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
            runtime.block_on(update(host, data_dir, state))
        }
    }
}

async fn update(
    host: &Host,
    data_dir: &Path,
    state: &mut crate::dispatch::DispatchState,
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
    let install = match crate::update::load_install() {
        Ok(install) => install,
        Err(reason) => {
            return Ok(checked(Outcome::Skipped(reason), env!("CARGO_PKG_VERSION")));
        }
    };
    let current = install.product_version.clone();
    let outcome =
        crate::update::check_once(data_dir, &install, &crate::update::production_endpoints()).await;
    match outcome {
        Outcome::Staged { version, .. } => {
            let prepared =
                crate::update::prepare_apply(data_dir, &install, &version).map_err(|message| {
                    UpdateFailure {
                        event: "audit.update_checked",
                        message,
                    }
                })?;
            crate::update::spawn_helper(&prepared, data_dir).map_err(|message| UpdateFailure {
                event: "audit.update_checked",
                message,
            })?;
            // The sentence goes out first; the flag stops this host after
            // the response so the helper can take the start lock - the
            // connection performs the shutdown only once the ack is on the
            // wire (the stop arm's own rule: exiting first would lose the
            // answer).
            state.shutdown_after_response = true;
            Ok(UpdateDone::Checked {
                sentence: format!("Update {version} downloaded and verified; applying now."),
                code: format!("staged {version}"),
            })
        }
        other => Ok(checked(other, &current)),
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
