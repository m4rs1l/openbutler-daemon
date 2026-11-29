//! The spawn seam between dispatch and the turn loop: dispatch accepts a
//! turn and hands it over; everything after that is background work whose
//! failures become notices, never the response — the shape of the legacy
//! `controller.sendMessage` fire-and-forget.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use openbutler_protocol::SessionEntryMeta;
use openbutler_protocol::entry::{NoticeTone, SessionEntry};
use tokio::runtime::Handle;

use super::events::PublishSnapshot;
use super::{TurnError, TurnRequest, TurnRunner};
use crate::sidecar::{DoorConfig, SidecarDoor};
use crate::state;

/// What dispatch does with an accepted turn. The receiver is `Arc<Self>`
/// so the spawned task can own a share of the executor.
pub trait TurnExecutor: Send + Sync {
    fn spawn_turn(self: Arc<Self>, session_id: String, request: TurnRequest);
    /// `session.approve`: resolves the pending approval of the session's
    /// running turn (id-guarded) and reports whether one matched — a
    /// stale id or an inactive session is the source's silent no-op.
    /// Synchronous: the queue's locks are all short, never spanning an
    /// await, so dispatch stays a sync surface.
    fn approve(&self, session_id: &str, approval_id: &str, approved: bool) -> bool;
    /// `session.stop`: asks the session's runner to end its turn
    /// (id-less fire-and-forget, like the source's `controller.stop`).
    /// `keep_queue` is the source's `keepQueue === true`: the queued
    /// sends survive the stop; without it they are cancelled. Returns
    /// whether a runner existed; a chat with no live turn reports
    /// false and the action still answers.
    fn stop(&self, session_id: &str, keep_queue: bool) -> bool;
    /// `session.answer`: resolves the session's waiting question
    /// (id-guarded; a stale id no-ops like the source's
    /// `answerQuestion`). `None` is the dismissal the source sends.
    fn answer(&self, session_id: &str, question_id: &str, answer: Option<String>) -> bool;
    /// Whether a session's run is still live (`session.new` refuses to
    /// open a chat while the current one runs).
    fn is_busy(&self, session_id: &str) -> bool;

    /// Records the state a client was just handed (attach). The next publish
    /// diffs from it, so the first chunk of a turn is never taken for
    /// "already sent". A default no-op keeps test doubles simple.
    fn seed_baseline(&self, session_id: &str, snapshot: PublishSnapshot) {
        let _ = (session_id, snapshot);
    }
    /// `session.queue`: steers or removes one queued message of the
    /// session (id-guarded like the source's `manageQueuedMessage`);
    /// the runner's refusals are the client's error text.
    fn manage_queue(
        &self,
        session_id: &str,
        message_id: &str,
        action: crate::agent::QueueAction,
    ) -> Result<(), String>;
    /// `session.compact`: run (or defer) the session's compaction — the
    /// source's fire-and-forget `controller.compact`, whose failures
    /// become `Could not compact the session: …` notices, never the
    /// response.
    fn compact(self: Arc<Self>, session_id: String, recovery: bool);
    /// Whether a session has a live runner without opening one — the
    /// schedule pump's `findSessionController`: the run attaches to the
    /// origin only while that session still exists, and must never
    /// create it just to ask.
    fn has_live_session(&self, session_id: &str) -> bool;

    fn stop_all(&self) {}

    fn busy_count(&self) -> usize {
        0
    }

    fn shutdown(self: Arc<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
    /// Spawns a turn and hands back a receiver that settles when the
    /// enqueued turn ends — the schedule pump's awaited
    /// `controller.sendMessage`. `Err` is the turn error (already
    /// noticed on the record), `Ok` the settled run.
    fn spawn_turn_for_event(
        self: Arc<Self>,
        session_id: String,
        request: TurnRequest,
    ) -> tokio::sync::oneshot::Receiver<Result<(), String>>;
}

/// The production executor: one shared door (spawned on first use — an
/// idle daemon never pays for the sidecar) and one runner per session, so
/// two sends for the same chat can never write its record concurrently.
pub struct DoorExecutor {
    data_dir: PathBuf,
    config: DoorConfig,
    door: tokio::sync::Mutex<Option<SidecarDoor>>,
    runners: Mutex<HashMap<String, Arc<TurnRunner>>>,
    runner_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Baseline snapshots handed to clients before their runner existed.
    pending_baselines: Mutex<HashMap<String, PublishSnapshot>>,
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
            pending_baselines: Mutex::new(HashMap::new()),
            host,
        }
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
                    let (door, _ready) = SidecarDoor::spawn(self.config.clone()).await?;
                    *guard = Some(door.clone());
                    door
                }
            }
        };
        let runner =
            Arc::new(TurnRunner::open(&self.data_dir, session_id, door, self.host.clone()).await?);
        // A client attached before this runner existed: the snapshot it was
        // handed is the baseline the first publish must diff from.
        if let Some(seed) = self
            .pending_baselines
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id)
        {
            runner.seed_baseline(seed);
        }
        self.runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.to_owned(), Arc::clone(&runner));
        Ok(runner)
    }
}

impl TurnExecutor for DoorExecutor {
    fn seed_baseline(&self, session_id: &str, snapshot: PublishSnapshot) {
        let existing = self
            .runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned();
        match existing {
            Some(runner) => runner.seed_baseline(snapshot),
            None => {
                self.pending_baselines
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(session_id.to_owned(), snapshot);
            }
        }
    }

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
                        report_turn_error(&self.data_dir, &session_id, &error);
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
                report_turn_error(&self.data_dir, &session_id, &error.to_string());
            }
        });
    }

    fn approve(&self, session_id: &str, approval_id: &str, approved: bool) -> bool {
        // No runner means no running turn — the source's controller
        // would not exist either, and the id simply no-ops. An approve
        // must never spawn the door.
        let runner = self
            .runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .map(Arc::clone);
        match runner {
            Some(runner) => runner.resolve_approval(approval_id, approved),
            None => false,
        }
    }

    fn stop(&self, session_id: &str, keep_queue: bool) -> bool {
        // Like the source: no runner, no stop (and never spawn the door
        // just to cancel something that is not running).
        let runner = self
            .runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .map(Arc::clone);
        match runner {
            Some(runner) => {
                runner.stop(keep_queue);
                true
            }
            None => false,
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

    fn answer(&self, session_id: &str, question_id: &str, answer: Option<String>) -> bool {
        let runner = self
            .runners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .map(Arc::clone);
        match runner {
            Some(runner) => runner.answer_question(question_id, answer),
            None => false,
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
                report_compact_error(&self.data_dir, &session_id, &error);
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
                        report_turn_error(&self.data_dir, &session_id, &error);
                        let _ = tx.send(Err(error.to_string()));
                        return;
                    }
                }
            }
            match self.runner_for(&session_id).await {
                Ok(runner) => runner.enqueue_for_event(request, tx),
                Err(error) => {
                    report_turn_error(&self.data_dir, &session_id, &error.to_string());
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
    images: &[super::QueuedImage],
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
pub(crate) fn report_turn_error(data_dir: &Path, session_id: &str, error: &str) {
    push_session_notice(
        data_dir,
        session_id,
        format!("Could not send the message: {error}"),
    );
}

/// The compact path's counterpart (daemon-host L3518): setup failures
/// that happened before the engine.
pub(crate) fn report_compact_error(data_dir: &Path, session_id: &str, error: &str) {
    push_session_notice(
        data_dir,
        session_id,
        format!("Could not compact the session: {error}"),
    );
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
            spawn_timeout: Duration::from_secs(4),
            idle_kill: Duration::from_secs(3600),
            drain_max: Duration::from_millis(900),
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
        let draft = crate::dispatch::session_write::create_draft(&host, &dir);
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
