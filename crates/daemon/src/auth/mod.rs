//! Remote admission state: the user accounts, the sign-in throttle and the
//! device sessions it mints.
//!
//! The wire contract for the frames that reach these lives in
//! `openbutler_protocol::auth`; this module is the daemon side that actually
//! says yes or no.

pub(crate) mod admission;
pub mod service;
pub mod throttle;

pub use crate::store::device_sessions::{
    IssuedSession, SESSION_TTL_MS, SessionStore, SessionSummary, VerifiedSession,
};
pub use crate::store::users::{AccountSummary, MIN_PASSWORD_LENGTH, UserStore};
pub use service::{AuthService, ClientSession, LoginFailure};
pub use throttle::SignInGate;
/// Everything a credential operation can fail with. The messages are the
/// fixed wordings, verbatim — they are part of the wire contract.
#[derive(Debug, thiserror::Error)]
/// Authentication failure (missing, expired, or unknown credential).
pub enum AuthError {
    /// An I/O failure underneath (the message is the OS's own).
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// There is no admin account yet.
    #[error(
        "This host has no admin account yet. Create one on the host machine with: openbutler user add"
    )]
    NoAccount,
    /// Several accounts exist and the current-password form does not name one.
    #[error("This host has several users; change each password from its own account.")]
    MultiUserPasswordChange,
    /// The username is already held by another account.
    #[error("That username is already taken.")]
    UsernameTaken,
    /// The named account does not exist.
    #[error("No such user.")]
    UserNotFound,
    /// An account asked to remove itself.
    #[error("You cannot remove your own account.")]
    SelfRemoval,
    /// The removal would leave no admin standing.
    #[error("The last admin account cannot be removed.")]
    LastAdminRemoval,
    /// The disable would leave no enabled admin standing.
    #[error("The last admin account cannot be disabled.")]
    LastAdminDisable,
    /// The role is not one of the two the store defines.
    #[error("Role must be admin or member.")]
    InvalidRole,
    /// An admin account already exists.
    #[error(
        "An admin account already exists. Change its password on the host with: openbutler admin passwd"
    )]
    AccountExists,
    /// The account file exists but is not JSON.
    #[error("The admin account at {path} is not valid JSON. Fix or delete it to create a new one.")]
    AccountNotJson { path: String },
    /// The account file parses but is not a mapping.
    #[error("The admin account at {path} must be a JSON object.")]
    AccountNotObject { path: String },
    /// A required field is missing from the account file.
    #[error("The admin account at {path} is missing its {field} field.")]
    AccountMissingField { path: String, field: &'static str },
    /// The account file parses but does not describe an account.
    #[error("The admin account at {path} has an empty username or hash.")]
    AccountMalformed { path: String },
    /// The username is empty or over the cap.
    #[error("The username needs 1-64 characters.")]
    AccountUsernameInvalid,
    /// The password is under the floor.
    #[error("The password needs at least 8 characters.")]
    PasswordTooShort,
    #[error(
        "The password needs at most {} characters.",
        openbutler_protocol::constants::MAX_PASSWORD_LENGTH
    )]
    PasswordTooLong,
    /// The current password of `admin passwd` did not match.
    #[error("That is not the current admin password.")]
    WrongPassword,
    /// The password hasher refused (a broken stored record, entropy, or
    /// parameters it cannot read).
    #[error("The admin password hasher refused: {0}")]
    Hash(String),
    /// The account already holds the maximum number of devices.
    #[error("{}", openbutler_protocol::auth::TOO_MANY_DEVICES)]
    TooManySessions,
    /// The session store is not JSON.
    #[error("The session store at {path} is not valid JSON. Fix or delete it to sign in again.")]
    SessionStoreNotJson { path: String },
    /// The session store parses but is not a mapping.
    #[error("The session store at {path} must be a JSON object.")]
    SessionStoreNotObject { path: String },
    /// A session record is missing a field or cannot be decoded.
    #[error("The session store at {path} has a malformed session record.")]
    SessionStoreMalformed { path: String },
    /// The transactional session store could not be opened or updated.
    #[error("The session store at {path} could not be updated: {message}")]
    SessionStoreDatabase { path: String, message: String },
    /// The OS would not provide entropy for a stored credential.
    #[error("Could not read system entropy for a credential: {0}")]
    Entropy(String),
}

/// The remote admission deadline: a socket that sends nothing is closed, so
/// an open port never holds an unauthenticated connection alive.
/// (TypeScript `REMOTE_AUTH_TIMEOUT_MS = 10_000`.)
pub const REMOTE_AUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Epoch milliseconds — the clock every credential gate shares (the
/// daemon-wide reading lives in `ledger::now_ms`).
pub(crate) fn now_ms() -> u64 {
    crate::ledger::now_ms().max(0) as u64
}

/// The wire stamp of an epoch-millisecond value: the TypeScript format
/// (`YYYY-MM-DDTHH:MM:SS.mmmZ`). One formatter for every credential stamp, so
/// the account and the sessions cannot drift into two shapes.
pub(crate) fn iso_from_ms(ms: u64) -> String {
    let stamp = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        stamp.year(),
        u8::from(stamp.month()),
        stamp.day(),
        stamp.hour(),
        stamp.minute(),
        stamp.second(),
        stamp.millisecond()
    )
}

/// The current time in the same shape.
pub(crate) fn creation_stamp() -> String {
    iso_from_ms(now_ms())
}

/// Lowercase hex, the encoding every secret id, salt, and code uses.
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Equal-length, content-oblivious comparison. Every credential check in
/// the daemon (stored tokens, pairing codes, browser cookies) funnels
/// through it, so there is exactly one constant-time routine.
pub(crate) fn ct_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}
