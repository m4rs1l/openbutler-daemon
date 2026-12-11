//! The notification service: one human-facing inbox, produced and read
//! through the daemon.
//!
//! The three planes stay apart on purpose (design decision, 2026-12-01):
//! the operational log is for diagnostics, the audit chain is security
//! evidence, and a notification is one thing only — a person should know
//! or act on something. Producers are daemon subsystems today and any
//! signed-in client through `notifications.emit` tomorrow; the inbox
//! itself lives here with identity, redaction and the read state, and a
//! client renders what this service returns without computing anything.
//!
//! Writes go through the ledger's single writable connection (schema and
//! WAL discipline included); reads open read-only and never create the
//! database. Dedupe is a table constraint: one `dedupeKey`, one
//! notification, ever — the idempotency key a producer needs to say the
//! same thing twice without burying the inbox.

use std::path::Path;

use openbutler_protocol::notifications::{
    BODY_MAX, DEDUPE_KEY_MAX, LEVELS, NotificationView, TITLE_MAX, is_valid_kind,
};

/// What a producer submits. `source` is who produced it: `local`, a
/// session id, or `daemon` for the host's own subsystems.
pub struct Emit {
    /// `category.thing`.
    pub kind: String,
    /// `info`, `warn` or `error`.
    pub level: String,
    /// The short headline.
    pub title: String,
    /// The longer text.
    pub body: String,
    /// The session this points at, when it has one.
    pub session: Option<String>,
    /// One key, one notification — omitted means "always insert".
    pub dedupe_key: Option<String>,
    /// Extra structured detail; credential-shaped values never persist.
    pub extra: Option<serde_json::Map<String, serde_json::Value>>,
    /// Who produced it.
    pub source: String,
    /// The account whose inbox this belongs to; empty only for
    /// daemon/machine rows an unrestricted caller reads.
    pub user_id: String,
}

/// Validates every field against the protocol's contract. The sentences
/// are the host's own (the copy lives here, not in the protocol).
fn validate(emit: &Emit) -> Result<(), String> {
    if !is_valid_kind(&emit.kind) {
        return Err(
            "kind must be category.thing - ascii letters, digits, underscores - up to 64 characters."
                .to_owned(),
        );
    }
    if !LEVELS.contains(&emit.level.as_str()) {
        return Err("level must be info, warn or error.".to_owned());
    }
    if emit.title.is_empty() || emit.title.len() > TITLE_MAX {
        return Err(format!(
            "title must be 1-{TITLE_MAX} characters (UTF-8 bytes)."
        ));
    }
    if emit.body.len() > BODY_MAX {
        return Err(format!(
            "body must be at most {BODY_MAX} characters (UTF-8 bytes)."
        ));
    }
    if let Some(key) = &emit.dedupe_key
        && (key.is_empty() || key.len() > DEDUPE_KEY_MAX)
    {
        return Err(format!(
            "dedupeKey must be 1-{DEDUPE_KEY_MAX} characters (UTF-8 bytes)."
        ));
    }
    if let Some(session) = &emit.session
        && session.len() > 64
    {
        return Err("session must be at most 64 characters.".to_owned());
    }
    // `extra` is the one unbounded field (every sibling field caps):
    // without a ceiling a member could store frame-sized blobs per
    // emit at the pace refill rate. The serialized form caps at
    // 16 KiB — generous for structured detail, closed for bulk.
    if let Some(extra) = &emit.extra
        && serde_json::to_string(extra)
            .map(|text| text.len())
            .unwrap_or(usize::MAX)
            > EXTRA_MAX_BYTES
    {
        return Err(format!(
            "extra must serialize to at most {EXTRA_MAX_BYTES} bytes."
        ));
    }
    Ok(())
}

/// The serialized `extra` ceiling (see the validate arm).
const EXTRA_MAX_BYTES: usize = 16 * 1024;

/// Credential-shaped values never reach the inbox — the same scrub the
/// operational log and the audit chain use.
fn redact(
    extra: serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::new();
    for (key, value) in extra {
        let clean = crate::logging::redact(&value, Some(&key));
        out.insert(key, clean);
    }
    out
}

/// Inserts one notification (redacting `extra` first). With a dedupe key
/// the insert is idempotent: a second emit of the same key returns the
/// existing row and `true`, and the inbox never grows a duplicate.
pub fn emit(data_dir: &Path, emit: Emit) -> Result<(NotificationView, bool), String> {
    validate(&emit)?;
    let id = crate::id::NOTIF.mint();
    let created_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let extra_json = emit
        .extra
        .map(redact)
        .map(|value| serde_json::to_string(&value).map_err(|error| error.to_string()))
        .transpose()?;

    let row = crate::store::notifications::NewRow {
        id,
        kind: emit.kind,
        level: emit.level,
        title: emit.title,
        body: emit.body,
        session: emit.session,
        source: emit.source,
        dedupe_key: emit.dedupe_key,
        extra_json,
        created_at,
        user_id: emit.user_id,
    };
    crate::store::notifications::upsert(data_dir, row)
}

/// The inbox answer: newest first, filtered, plus the live unread
/// count (computed in the same read so the two can never disagree).
/// `account` scopes the inbox when given.
pub fn list(
    data_dir: &Path,
    limit: usize,
    unread_only: bool,
    kind: Option<&str>,
    account: Option<&str>,
) -> (Vec<NotificationView>, usize) {
    crate::store::notifications::list(data_dir, limit, unread_only, kind, account)
}

/// The unread count alone — what `status` reports, scoped the same
/// way. A missing inbox is zero, never an error.
pub fn unread_count(data_dir: &Path, account: Option<&str>) -> usize {
    crate::store::notifications::unread_count(data_dir, account)
}

/// Marks one notification read (`Some(id)`) or the whole scoped
/// inbox (`None`). Returns how many rows actually changed:
/// already-read rows, unknown ids and other accounts' rows count
/// as nothing.
pub fn mark_read(
    data_dir: &Path,
    id: Option<&str>,
    account: Option<&str>,
) -> Result<usize, String> {
    crate::store::notifications::mark_read(data_dir, id, account)
}
