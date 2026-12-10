//! Workspace records: which account owns which root, on which execution
//! host, and how it was chosen. Rows live in `openbutler.db`; the
//! attachment binds a session to one of these ids.

use std::path::{Path, PathBuf};

use openbutler_protocol::session::{ExecutionHost, WorkspaceKind};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::auth::AuthError;
use crate::id;
use crate::ledger;

/// The one-shot guard: the backfill runs once per data directory, however
/// the process died the first time (the `device_sessions_migrated` pattern).
const MIGRATION_KEY: &str = "workspaces_migrated";

/// One registered record's fields; the id is what an attachment binds
/// to, the owner is the account (empty for the machine identity), and
/// the rest describe where and how the root runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRecord {
    /// The record id (`wsk-…`), the key an attachment binds to.
    pub id: String,
    /// The owning account; the empty owner is the machine identity.
    pub owner: String,
    /// Where this root's tool calls execute.
    pub host: ExecutionHost,
    /// How the root came to exist.
    pub kind: WorkspaceKind,
    /// The root directory as stored.
    pub root: String,
    /// Creation stamp in epoch milliseconds.
    pub created_at_ms: i64,
    /// When the owner acknowledged the informed root warning for this
    /// root; `None` = not yet (the attach answer rides the sentence
    /// along until then).
    pub root_warning_acknowledged_at: Option<i64>,
    /// The machine this root's files live on — stamped once at selection
    /// (the payload's `originId`, else this install's `machine_id`) and
    /// never rewritten; the routing key a job offer follows to the
    /// origin's executor (spec: remote client executor). Never empty
    /// after migration.
    pub origin: String,
    /// Whether this record may execute on the daemon machine at all:
    /// stamped from the creating connection's locality (machine-local
    /// stamps 1, a remote selection for this daemon is refused before
    /// it lands). Routing consults this provenance, never the origin
    /// string alone, when it picks the local backend.
    pub local_ok: bool,
}

/// The store. Every method is safe on a fresh data directory.
pub struct WorkspaceStore {
    data_dir: PathBuf,
}

/// The database encoding of the host: `host_str` writes what
/// `parse_host` reads, and this text never reaches the wire — the
/// protocol's serde renames own that spelling, pinned on their side.
fn host_str(host: ExecutionHost) -> &'static str {
    match host {
        ExecutionHost::Client => "client",
        ExecutionHost::Container => "container",
    }
}

fn kind_str(kind: WorkspaceKind) -> &'static str {
    match kind {
        WorkspaceKind::Selected => "selected",
        WorkspaceKind::Scratch => "scratch",
    }
}

/// A stored row's host/kind text decoded; a corrupt value fails the
/// query that carried it, and that query site names the real database
/// path — never a silent default, never a table name in a path field.
fn parse_host(text: &str) -> Result<ExecutionHost, String> {
    match text {
        "client" => Ok(ExecutionHost::Client),
        "container" => Ok(ExecutionHost::Container),
        other => Err(format!("unknown host `{other}`")),
    }
}

fn parse_kind(text: &str) -> Result<WorkspaceKind, String> {
    match text {
        "selected" => Ok(WorkspaceKind::Selected),
        "scratch" => Ok(WorkspaceKind::Scratch),
        other => Err(format!("unknown kind `{other}`")),
    }
}

fn database_error(data_dir: &Path, error: impl std::fmt::Display) -> AuthError {
    AuthError::SessionStoreDatabase {
        path: ledger::db_path(data_dir).display().to_string(),
        message: error.to_string(),
    }
}

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceRecord> {
    let host: String = row.get(2)?;
    let kind: String = row.get(3)?;
    let local_ok: i64 = row.get(8)?;
    let local_ok = match local_ok {
        0 => false,
        1 => true,
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                8,
                rusqlite::types::Type::Integer,
                Box::new(std::io::Error::other(format!("unknown local_ok `{other}`"))),
            ));
        }
    };
    Ok(WorkspaceRecord {
        id: row.get(0)?,
        owner: row.get(1)?,
        host: parse_host(&host).map_err(|message| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::other(message)),
            )
        })?,
        kind: parse_kind(&kind).map_err(|message| {
            rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::other(message)),
            )
        })?,
        root: row.get(4)?,
        created_at_ms: row.get(5)?,
        root_warning_acknowledged_at: row.get(6)?,
        origin: row.get(7)?,
        local_ok,
    })
}

impl WorkspaceStore {
    /// Stamps the informed-root-warning ack on one of the caller's own
    /// records (owner-scoped: a foreign workspace is not this call's to
    /// acknowledge). Idempotent: a second ack keeps the first stamp.
    pub fn acknowledge_root_warning(
        &self,
        id: &str,
        owner: &str,
        now_ms: i64,
    ) -> Result<(), AuthError> {
        let connection = self.open()?;
        let updated = connection
            .execute(
                "UPDATE workspaces SET root_warning_acknowledged_at = ?3
                 WHERE id = ?1 AND owner = ?2
                   AND root_warning_acknowledged_at IS NULL",
                params![id, owner, now_ms],
            )
            .map_err(|error| database_error(&self.data_dir, error))?;
        if updated == 0 {
            // Either the ack already stands (idempotent no-op) or the
            // record is someone else's (refused): the row decides.
            let owner_of_record: Option<String> = connection
                .query_row("SELECT owner FROM workspaces WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .optional()
                .map_err(|error| database_error(&self.data_dir, error))?;
            match owner_of_record {
                None => {
                    return Err(AuthError::SessionStoreDatabase {
                        path: ledger::db_path(&self.data_dir).display().to_string(),
                        message: "no such workspace".to_owned(),
                    });
                }
                Some(owner_of_record) if owner_of_record != owner => {
                    return Err(AuthError::SessionStoreDatabase {
                        path: ledger::db_path(&self.data_dir).display().to_string(),
                        message: "not this account's workspace".to_owned(),
                    });
                }
                Some(_) => {}
            }
        }
        Ok(())
    }
    /// The store lives beside the rest of the data directory.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
        }
    }

    /// The store's open path: the writable ledger, then the one-shot
    /// backfill — the same shape as the device session store's legacy
    /// import, so the guard is stamped where every later reader passes
    /// through it.
    fn open(&self) -> Result<Connection, AuthError> {
        let mut connection = ledger::open_writable(&self.data_dir)
            .map_err(|error| database_error(&self.data_dir, error))?;
        self.migrate_once(&mut connection)?;
        Ok(connection)
    }

    /// The read path: a readonly connection in the steady state, the
    /// store's convention for every query. The one-shot backfill still
    /// lands on the first read after an upgrade through the writable
    /// fallback, and a fresh directory answers empty without conjuring
    /// a database it never had.
    fn open_read(&self) -> Result<Option<Connection>, AuthError> {
        let Some(connection) = ledger::open_readonly(&self.data_dir)
            .map_err(|error| database_error(&self.data_dir, error))?
        else {
            return Ok(None);
        };
        match self.guard(&connection) {
            Ok(true) => Ok(Some(connection)),
            // Unguarded, or a schema the readonly open sees no key in:
            // the writable path applies the schema and runs the backfill.
            Ok(false) | Err(_) => Ok(Some(self.open()?)),
        }
    }

    /// Backfills one record per distinct (owner, root) pair the owned
    /// sessions carry; sessions without an owner (the host-wide legacy
    /// view) and sessions without a root are skipped. Returns how many
    /// rows this run inserted — zero once the guard is stamped, and zero
    /// on a crash-retry whose rows already landed.
    ///
    /// A root under the scratch base is labelled `Scratch`, not
    /// `Selected`: `create_draft` pre-fills every new session with its
    /// scratch path, so root presence alone never proves a choice — the
    /// same fact that makes the attach kind caller-supplied.
    pub fn migrate_owned_session_roots(&self) -> Result<usize, AuthError> {
        let mut connection = ledger::open_writable(&self.data_dir)
            .map_err(|error| database_error(&self.data_dir, error))?;
        self.migrate_once(&mut connection)
    }

    fn migrate_once(&self, connection: &mut Connection) -> Result<usize, AuthError> {
        if self.guard(connection)? {
            return Ok(0);
        }
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| database_error(&self.data_dir, error))?;
        // Re-check inside the write lock: two processes may pass the
        // outer check together; only the first one migrates.
        if self.guard(&transaction)? {
            transaction
                .commit()
                .map_err(|error| database_error(&self.data_dir, error))?;
            return Ok(0);
        }
        let pairs = {
            let mut statement = transaction
                .prepare(
                    "SELECT DISTINCT so.user_id, os.workspace_root
                     FROM session_owners so
                     JOIN openbutler_sessions os ON os.session_id = so.session_id
                     WHERE os.workspace_root IS NOT NULL AND os.workspace_root <> ''",
                )
                .map_err(|error| database_error(&self.data_dir, error))?;
            let rows = statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|error| database_error(&self.data_dir, error))?;
            let mut pairs = Vec::new();
            for row in rows {
                pairs.push(row.map_err(|error| database_error(&self.data_dir, error))?);
            }
            pairs
        };
        let scratch_base = crate::config::scratch_base();
        let mut created = 0usize;
        for (owner, root) in pairs {
            // Scratch roots are not workspaces (the owner's model: the
            // junk drawer never becomes the work surface): the old
            // auto-filled drafts land on the sandbox default instead
            // of a record.
            if Path::new(&root).starts_with(&scratch_base) {
                continue;
            }
            created += transaction
                .execute(
                    "INSERT INTO workspaces (id, owner, host, kind, root, origin, created_at_ms, root_warning_acknowledged_at, local_ok)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(owner, root) DO NOTHING",
                    params![
                        id::WORKSPACE.mint(),
                        owner,
                        host_str(ExecutionHost::Client),
                        kind_str(WorkspaceKind::Selected),
                        root,
                        crate::config::machine_id(&self.data_dir),
                        ledger::now_ms(),
                        None::<i64>,
                        // Grandfathered rows are this machine's own
                        // (the same-machine era they were stamped in).
                        1_i64
                    ],
                )
                .map_err(|error| database_error(&self.data_dir, error))?;
        }
        transaction
            .execute(
                "INSERT INTO openbutler_state (key, value) VALUES (?1, '1')",
                [MIGRATION_KEY],
            )
            .map_err(|error| database_error(&self.data_dir, error))?;
        transaction
            .commit()
            .map_err(|error| database_error(&self.data_dir, error))?;
        Ok(created)
    }

    fn guard(&self, connection: &Connection) -> Result<bool, AuthError> {
        let stamped: Option<String> = connection
            .query_row(
                "SELECT value FROM openbutler_state WHERE key = ?1",
                [MIGRATION_KEY],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| database_error(&self.data_dir, error))?;
        Ok(stamped.is_some())
    }

    /// The record for (owner, root): created on first sight with this
    /// host and kind, identity facts (id, origin, host, kind) never
    /// rewritten afterwards - but locality IS re-stamped on every
    /// sight: a later attach resolving foreign seals a grandfathered
    /// row, and a machine-local one re-admits a reset row. Without
    /// the update arm a reset (`local_ok = 0`) could never heal.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert(
        &self,
        owner: &str,
        host: ExecutionHost,
        kind: WorkspaceKind,
        root: &str,
        origin: impl Into<String>,
        local_ok: bool,
        now_ms: u64,
    ) -> Result<WorkspaceRecord, AuthError> {
        let origin = origin.into();
        let now = i64::try_from(now_ms).map_err(|_| {
            database_error(
                &self.data_dir,
                "workspace timestamp is outside the database range",
            )
        })?;
        let mut connection = self.open()?;
        // One transaction: the insert and its read-back are a single
        // unit, the write discipline every store here follows, so a
        // future update or delete can never split the pair.
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| database_error(&self.data_dir, error))?;
        transaction
            .execute(
                "INSERT INTO workspaces (id, owner, host, kind, root, origin, created_at_ms, root_warning_acknowledged_at, local_ok)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(owner, root) DO UPDATE SET local_ok = excluded.local_ok",
                params![
                    id::WORKSPACE.mint(),
                    owner,
                    host_str(host),
                    kind_str(kind),
                    root,
                    &origin,
                    now,
                    None::<i64>,
                    i64::from(local_ok)
                ],
            )
            .map_err(|error| database_error(&self.data_dir, error))?;
        let record = transaction
            .query_row(
                "SELECT id, owner, host, kind, root, created_at_ms, root_warning_acknowledged_at, origin, local_ok
                 FROM workspaces WHERE owner = ?1 AND root = ?2",
                params![owner, root],
                read_row,
            )
            .map_err(|error| database_error(&self.data_dir, error))?;
        transaction
            .commit()
            .map_err(|error| database_error(&self.data_dir, error))?;
        Ok(record)
    }

    /// One record by id; an unknown id answers `None`.
    pub fn get(&self, id: &str) -> Result<Option<WorkspaceRecord>, AuthError> {
        let Some(connection) = self.open_read()? else {
            return Ok(None);
        };
        let record = connection
            .query_row(
                "SELECT id, owner, host, kind, root, created_at_ms, root_warning_acknowledged_at, origin, local_ok
                 FROM workspaces WHERE id = ?1",
                [id],
                read_row,
            )
            .optional()
            .map_err(|error| database_error(&self.data_dir, error))?;
        Ok(record)
    }

    /// One owner's records, newest first; another owner's rows never
    /// appear here.
    pub fn list_for_owner(&self, owner: &str) -> Result<Vec<WorkspaceRecord>, AuthError> {
        let Some(connection) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let mut statement = connection
            .prepare(
                "SELECT id, owner, host, kind, root, created_at_ms, root_warning_acknowledged_at, origin, local_ok
                 FROM workspaces WHERE owner = ?1
                 ORDER BY created_at_ms DESC, id",
            )
            .map_err(|error| database_error(&self.data_dir, error))?;
        let rows = statement
            .query_map(params![owner], read_row)
            .map_err(|error| database_error(&self.data_dir, error))?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row.map_err(|error| database_error(&self.data_dir, error))?);
        }
        Ok(records)
    }
}
