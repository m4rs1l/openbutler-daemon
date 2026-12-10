//! Shared remote authentication for the framed and HTTP doors.

use std::path::PathBuf;

use openbutler_protocol::auth::{
    LOGIN_FAILED, LOGIN_THROTTLED, NO_ACCOUNT, TOO_MANY_DEVICES, device_label,
    is_session_token_shape,
};
use openbutler_protocol::constants::{MAX_PASSWORD_LENGTH, MAX_USERNAME_LENGTH};
use openbutler_protocol::envelope::js_length;
use serde_json::json;

use super::{
    AuthError, IssuedSession, SessionStore, SignInGate, UserStore, VerifiedSession, now_ms,
};

/// A verified remote session carried by one connection.
pub type ClientSession = VerifiedSession;

/// Public login failure classes. Internal store details never cross the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginFailure {
    Throttled,
    Invalid,
    Failed,
    NoAccount,
    TooMany,
    AlreadySignedIn,
    Internal,
}

impl LoginFailure {
    pub fn message(self) -> &'static str {
        match self {
            Self::Throttled => LOGIN_THROTTLED,
            Self::Invalid | Self::Failed => LOGIN_FAILED,
            Self::NoAccount => NO_ACCOUNT,
            Self::TooMany => TOO_MANY_DEVICES,
            Self::AlreadySignedIn => openbutler_protocol::auth::ALREADY_SIGNED_IN,
            Self::Internal => "Sign-in is temporarily unavailable. Retry shortly.",
        }
    }
}

/// One authentication authority shared by every transport.
#[derive(Debug, Clone)]
pub struct AuthService {
    data_dir: PathBuf,
    gate: SignInGate,
}

impl AuthService {
    pub fn new(data_dir: PathBuf, gate: SignInGate) -> Self {
        Self { data_dir, gate }
    }

    pub async fn login(
        &self,
        username: &str,
        password: &str,
        device: &str,
    ) -> Result<IssuedSession, LoginFailure> {
        if !(1..=MAX_USERNAME_LENGTH).contains(&js_length(username))
            || !(1..=MAX_PASSWORD_LENGTH).contains(&js_length(password))
        {
            return Err(LoginFailure::Invalid);
        }
        let now = now_ms();
        let Some(permit) = self.gate.try_begin(username, now) else {
            return Err(LoginFailure::Throttled);
        };
        let data_dir = self.data_dir.clone();
        let username = username.to_owned();
        let password = password.to_owned();
        let device = device_label(&json!({ "device": device }));
        let result = tokio::task::spawn_blocking(move || {
            match UserStore::new(&data_dir).verify(&username, &password) {
                Ok(Some(user_id)) => {
                    let store = SessionStore::new(&data_dir);
                    // A repeat sign-in REPLACES this device's live
                    // sessions: the password just proved ownership,
                    // and a client that lost its credential must not
                    // be locked out by the session it cannot present
                    // (the orphan deadlock found in live testing).
                    // One session per device stays; other devices are
                    // untouched - the "already signed in" UX lives
                    // client-side, where the credential actually is.
                    store
                        .revoke_active(&user_id, &device, now)
                        .map_err(|_| LoginFailure::Internal)?;
                    store
                        .mint(&user_id, &device, now)
                        .map_err(|error| match error {
                            AuthError::TooManySessions => LoginFailure::TooMany,
                            AuthError::NoAccount => LoginFailure::NoAccount,
                            _ => LoginFailure::Internal,
                        })
                }
                Ok(None) => Err(LoginFailure::Failed),
                Err(AuthError::NoAccount) => Err(LoginFailure::NoAccount),
                Err(_) => Err(LoginFailure::Internal),
            }
        })
        .await;
        match result {
            Ok(Ok(issued)) => {
                permit.success();
                Ok(issued)
            }
            Ok(Err(LoginFailure::TooMany)) => {
                permit.success();
                Err(LoginFailure::TooMany)
            }
            Ok(Err(LoginFailure::Failed)) => {
                permit.failure();
                Err(LoginFailure::Failed)
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err(LoginFailure::Internal),
        }
    }

    pub async fn verify(&self, token: &str) -> Result<Option<ClientSession>, AuthError> {
        if !is_session_token_shape(token) {
            return Ok(None);
        }
        let data_dir = self.data_dir.clone();
        let token = token.to_owned();
        tokio::task::spawn_blocking(move || {
            SessionStore::new(&data_dir).verify_details(&token, now_ms())
        })
        .await
        .map_err(|error| AuthError::Io(std::io::Error::other(error.to_string())))?
    }
}
