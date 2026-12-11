//! `settings.reload`: re-read the host's settings; answer with `status()`.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::json;

use super::super::{Host, failure, success};

pub(crate) fn reload(host: &Host, data_dir: &Path, request: &DaemonRequest) -> DaemonResponse {
    // The source handler answers a successful reload with `status()`.
    match host.reload_settings(data_dir) {
        Ok(()) => success(
            request,
            serde_json::to_value(host.status()).unwrap_or_else(|_| json!({})),
        ),
        Err(error) => failure(request, error.to_string()),
    }
}
