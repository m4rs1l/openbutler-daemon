//! The snapshot arms over dispatch: `admin.backup`, `.backup-list`,
//! `.backup-delete` and `.backup-restore`.
//!
//! The snapshot writes host files, so the host writes them — the
//! same boundary as the login entry, one directory per ask. Every
//! write is audited under its own `audit.backup_*` event; the list
//! is read-only and carries no audit row.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};

use super::{DispatchState, Host, audit_event, failure, success};

pub(super) fn snapshot(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    match crate::backup::run(data_dir) {
        Ok(payload) => {
            audit_event(data_dir, state, "audit.backup_taken", "", "ok", "");
            success(request, payload)
        }
        Err(error) => {
            audit_event(data_dir, state, "audit.backup_taken", "", "failed", &error);
            failure(request, error)
        }
    }
}

pub(super) fn list(data_dir: &Path, request: &DaemonRequest) -> DaemonResponse {
    match crate::backup::list(data_dir, request) {
        Ok(payload) => success(request, payload),
        Err(error) => failure(request, error),
    }
}

pub(super) fn delete(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    match crate::backup::delete(data_dir, request) {
        Ok(payload) => {
            audit_event(
                data_dir,
                state,
                "audit.backup_deleted",
                payload["id"].as_str().unwrap_or(""),
                "ok",
                "",
            );
            success(request, payload)
        }
        Err(error) => {
            audit_event(
                data_dir,
                state,
                "audit.backup_deleted",
                "",
                "failed",
                &error,
            );
            failure(request, error)
        }
    }
}

pub(super) fn restore(
    host: &Host,
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    match crate::backup::restore_prepare(data_dir, request) {
        Ok(payload) => {
            audit_event(
                data_dir,
                state,
                "audit.backup_restored",
                payload["id"].as_str().unwrap_or(""),
                "ok",
                "",
            );
            // The swap runs with the host down (post-serve, in
            // main); the control plane's health pass brings the
            // host back on the restored state.
            host.request_shutdown();
            success(request, payload)
        }
        Err(error) => {
            audit_event(
                data_dir,
                state,
                "audit.backup_restored",
                "",
                "failed",
                &error,
            );
            failure(request, error)
        }
    }
}
