//! `DoorExecutor`: the production `TurnExecutor` over the sidecar door —
//! one shared door (spawned on first use) and one runner per session.
//! The kernel still names `crate::sidecar` types directly; this module
//! owns the session runners over the shared door.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use openbutler_protocol::SessionEntryMeta;
use openbutler_protocol::entry::{NoticeTone, SessionEntry};
use tokio::runtime::Handle;

use super::super::{TurnError, TurnRequest, TurnRunner};
use super::TurnExecutor;
use crate::sidecar::{DoorConfig, SidecarDoor};
use crate::state;

/// The production executor: one shared door (spawned on first use — an
/// idle daemon never pays for the sidecar) and one runner per session, so
/// two sends for the same chat can never write its record concurrently.
pub struct DoorExecutor {
    data_dir: PathBuf,
    config: DoorConfig,
    door: tokio::sync::Mutex<Option<SidecarDoor>>,
    runners: Mutex<HashMap<String, Arc<TurnRunner>>>,
    runner_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The host runners publish live state to; weak so an executor never
    /// pins the host's lifetime.
    host: std::sync::Weak<crate::dispatch::Host>,
}

impl DoorExecutor {
    /// Builds the production executor (door config plus a host weak ref).
    pub fn new(
        data_dir: PathBuf,
        config: DoorConfig,
        host: std::sync::Weak<crate::dispatch::Host>,
    ) -> Self {
        Self {
            data_dir,
            config,
            door: tokio::sync::Mutex::new(None),
            runners: Mutex::new(HashMap::new()),
            runner_locks: Mutex::new(HashMap::new()),
            host,
        }
    }

    /// The host-wide logger: turn failures are provider evidence with a
    /// session attached, written through the host so one file holds the
    /// whole picture. A dead host means a discarding logger — the notice
    /// still lands on the session record.
    fn logger(&self) -> crate::logging::Logger {
        self.host
            .upgrade()
            .map(|host| host.logger())
            .unwrap_or_else(crate::logging::Logger::discarded)
    }

    /// The session's runner, opening the door and the record on first use.
    async fn runner_for(&self, session_id: &str) -> Result<Arc<TurnRunner>, TurnError> {
        let create_lock = self
            .runner_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(session_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _creating = create_lock.lock().await;
        if let Some(runner) = self
            .runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
        {
            return Ok(Arc::clone(runner));
        }
        let door = {
            let mut guard = self.door.lock().await;
            match guard.as_ref() {
                Some(door) => door.clone(),
                None => {
                    let (door, _ready) =
                        SidecarDoor::spawn(self.config.clone(), self.logger()).await?;
                    // The origin relay forwards executor bytes
                    // through this one door; register it where the
                    // pump can reach it.
                    crate::executor::relay::register_door(&door);
                    if let Some(host) = self.host.upgrade() {
                        crate::executor::relay::register_registry(host.origin_registry());
                        crate::executor::relay::register_logger(host.logger());
                    }
                    *guard = Some(door.clone());
                    door
                }
            }
        };
        let runner =
            Arc::new(TurnRunner::open(&self.data_dir, session_id, door, self.host.clone()).await?);
        self.runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.to_owned(), Arc::clone(&runner));
        Ok(runner)
    }
}

impl TurnExecutor for DoorExecutor {
    fn spawn_turn(self: Arc<Self>, session_id: String, request: TurnRequest) {
        // The response has already gone out; from here failures are
        // notices on the record. Images are decoded and stored first —
        // the legacy `enqueueMessage` conversion.
        Handle::current().spawn(async move {
            let mut request = request;
            if !request.images.is_empty() {
                match convert_images(&self.data_dir, &session_id, &request.images) {
                    Ok(stored) => {
                        request.attachments.extend(stored);
                        request.images.clear();
                    }
                    Err(error) => {
                        report_turn_error(&self.data_dir, &session_id, &error, &self.logger());
                        return;
                    }
                }
            }
            let outcome = async {
                let runner = self.runner_for(&session_id).await?;
                runner.enqueue(request);
                Ok::<(), TurnError>(())
            }
            .await;
            if let Err(error) = outcome {
                report_turn_error(
                    &self.data_dir,
                    &session_id,
                    &error.to_string(),
                    &self.logger(),
                );
            }
        });
    }

    fn approve(
        &self,
        session_id: &str,
        approval_id: &str,
        approved: bool,
    ) -> super::ControlOutcome {
        // No runner means no running turn. An approve must never
        // spawn the door just to answer.
        let runner = self
            .runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .map(Arc::clone);
        match runner {
            Some(runner) => {
                if runner.resolve_approval(approval_id, approved) {
                    super::ControlOutcome::Applied
                } else {
                    super::ControlOutcome::StaleId
                }
            }
            None => super::ControlOutcome::NoRunner,
        }
    }

    fn stop(&self, session_id: &str, keep_queue: bool) -> super::ControlOutcome {
        // Never spawn the door just to cancel something that is not
        // running.
        let runner = self
            .runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .map(Arc::clone);
        match runner {
            Some(runner) => {
                runner.stop(keep_queue);
                super::ControlOutcome::Applied
            }
            None => super::ControlOutcome::NoRunner,
        }
    }

    /// Whether a session's run is still live (`session.new` refuses to
    /// open a chat while the current one runs).
    fn is_busy(&self, session_id: &str) -> bool {
        self.runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .is_some_and(|runner| runner.is_turn_active())
    }

    fn answer(
        &self,
        session_id: &str,
        question_id: &str,
        answer: Option<String>,
    ) -> super::ControlOutcome {
        let runner = self
            .runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .map(Arc::clone);
        match runner {
            Some(runner) => {
                if runner.answer_question(question_id, answer) {
                    super::ControlOutcome::Applied
                } else {
                    super::ControlOutcome::StaleId
                }
            }
            None => super::ControlOutcome::NoRunner,
        }
    }

    fn manage_queue(
        &self,
        session_id: &str,
        message_id: &str,
        action: crate::agent::QueueAction,
    ) -> Result<(), String> {
        // Like approve/stop: an inactive session never spawns the door —
        // no runner means no queue (and no run to steer into).
        let runner = self
            .runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .map(Arc::clone);
        match runner {
            Some(runner) => runner.manage_queue(message_id, action),
            None if action == crate::agent::QueueAction::Steer => {
                Err("There is no running task to steer.".to_owned())
            }
            None => Err("This message is no longer queued.".to_owned()),
        }
    }

    fn compact(self: Arc<Self>, session_id: String, recovery: bool) {
        // Like spawn_turn: the response is already gone; failures
        // become notices on the record.
        Handle::current().spawn(async move {
            let outcome = async {
                let runner = self
                    .runner_for(&session_id)
                    .await
                    .map_err(|error| error.to_string())?;
                runner.compact(recovery).await
            }
            .await;
            if let Err(error) = outcome {
                report_compact_error(&self.data_dir, &session_id, &error, &self.logger());
            }
        });
    }

    fn has_live_session(&self, session_id: &str) -> bool {
        // Read-only, like the source's findSessionController: an
        // existing runner is the session, and an absent one is never
        // created just to ask.
        self.runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(session_id)
    }

    fn stop_all(&self) {
        let runners = self
            .runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for runner in runners.values() {
            runner.stop(false);
        }
    }

    fn busy_count(&self) -> usize {
        let runners = self
            .runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        runners
            .values()
            .filter(|runner| runner.is_turn_active())
            .count()
    }

    fn shutdown(self: Arc<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let door = self.door.lock().await.take();
            if let Some(door) = door {
                door.shutdown().await;
            }
        })
    }

    fn spawn_turn_for_event(
        self: Arc<Self>,
        session_id: String,
        request: TurnRequest,
    ) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        Handle::current().spawn(async move {
            let mut request = request;
            if !request.images.is_empty() {
                match convert_images(&self.data_dir, &session_id, &request.images) {
                    Ok(stored) => {
                        request.attachments.extend(stored);
                        request.images.clear();
                    }
                    Err(error) => {
                        report_turn_error(&self.data_dir, &session_id, &error, &self.logger());
                        let _ = tx.send(Err(error.to_string()));
                        return;
                    }
                }
            }
            match self.runner_for(&session_id).await {
                Ok(runner) => runner.enqueue_for_event(request, tx),
                Err(error) => {
                    report_turn_error(
                        &self.data_dir,
                        &session_id,
                        &error.to_string(),
                        &self.logger(),
                    );
                    let _ = tx.send(Err(error.to_string()));
                }
            }
        });
        rx
    }
}

/// The legacy `enqueueMessage` image conversion: decode each payload
/// against its declared type, then store it content-addressed.
fn convert_images(
    data_dir: &Path,
    session_id: &str,
    images: &[super::super::QueuedImage],
) -> Result<Vec<openbutler_protocol::entry::FileAttachment>, String> {
    images
        .iter()
        .enumerate()
        .map(|(index, image)| {
            let bytes = state::decode_base64_image(
                &image.base64,
                &image.media_type,
                state::MAX_IMAGE_BYTES,
            )?;
            state::store_attachment(
                data_dir,
                session_id,
                &bytes,
                &format!("image-{}.png", index + 1),
                &image.media_type,
            )
        })
        .collect()
}

/// Best-effort `Could not send the message: …` notice (legacy wording).
/// A record that cannot be read cannot carry the notice — the legacy
/// controller held it in memory instead, and this build has no memory.
pub(crate) fn report_turn_error(
    data_dir: &Path,
    session_id: &str,
    error: &str,
    log: &crate::logging::Logger,
) {
    push_session_notice(
        data_dir,
        session_id,
        format!("Could not send the message: {error}"),
    );
    let mut fields = serde_json::Map::new();
    fields.insert("session".to_owned(), serde_json::json!(session_id));
    fields.insert("description".to_owned(), serde_json::json!(error));
    log.error("provider.turn_failed", fields);
}

/// The compact path's counterpart (daemon-host L3518): setup failures
/// that happened before the engine.
pub(crate) fn report_compact_error(
    data_dir: &Path,
    session_id: &str,
    error: &str,
    log: &crate::logging::Logger,
) {
    push_session_notice(
        data_dir,
        session_id,
        format!("Could not compact the session: {error}"),
    );
    let mut fields = serde_json::Map::new();
    fields.insert("session".to_owned(), serde_json::json!(session_id));
    fields.insert("description".to_owned(), serde_json::json!(error));
    log.error("provider.compact_failed", fields);
}

fn push_session_notice(data_dir: &Path, session_id: &str, text: String) {
    let _ = state::update_session(data_dir, session_id, true, |record| {
        record.entries.push(SessionEntry::Notice {
            meta: SessionEntryMeta {
                at: Some(chrono::Utc::now().timestamp_millis()),
                turn_id: None,
                ..SessionEntryMeta::default()
            },
            text,
            detail: None,
            tone: Some(NoticeTone::Error),
            cause: None,
        });
        Ok(true)
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::dispatch::Host;

    fn config() -> DoorConfig {
        DoorConfig {
            node_program: PathBuf::from("node"),
            node_args: Vec::new(),
            script: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/fake-sidecar.mjs"),
            mode: "ok".to_owned(),
            providers: Some(vec!["ok".to_owned()]),
            log_file: None,
            env: Vec::new(),
            spawn_timeout: Duration::from_secs(30),
            idle_kill: Duration::from_secs(3600),
            queue_max_wait: Duration::from_millis(2500),
            first_event_timeout: Duration::from_secs(1),
            inter_event_timeout: Duration::from_secs(1),
            concurrency: 4,
            line_cap: 64 * 1024,
        }
    }

    async fn fixture(tag: &str) -> (Arc<DoorExecutor>, Arc<Host>, String, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ob-executor-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let host = Arc::new(Host::new());
        let draft = crate::dispatch::session_write::create_draft(&dir, "", None);
        let id = draft.meta.id.clone();
        state::save_session(&dir, &draft, true).unwrap();
        let executor = Arc::new(DoorExecutor::new(
            dir.clone(),
            config(),
            Arc::downgrade(&host),
        ));
        (executor, host, id, dir)
    }

    #[tokio::test]
    async fn concurrent_first_use_creates_one_runner() {
        let (executor, _host, id, dir) = fixture("one-runner").await;
        let (left, right) = tokio::join!(executor.runner_for(&id), executor.runner_for(&id));
        let left = left.unwrap();
        let right = right.unwrap();
        assert!(Arc::ptr_eq(&left, &right));
        executor.shutdown().await;
        let _ = std::fs::remove_dir_all(dir);
    }
}
