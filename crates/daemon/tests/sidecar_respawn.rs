//! The door after a death. An idle kill or a crashed child must not turn
//! into a permanently dead door: the next call brings a replacement up.
//! Every test here fails without the lazy respawn.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use openbutler_daemon::sidecar::{
    CallStream, DoorConfig, DoorError, DoorState, Lane, SidecarDoor, sidecar_call,
};
use openbutler_protocol::sidecar::SidecarEvent;

fn fixture_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ob-respawn-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(dir: &Path, idle: Duration) -> DoorConfig {
    DoorConfig {
        node_program: PathBuf::from("node"),
        node_args: Vec::new(),
        script: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-sidecar.mjs"),
        mode: "ok".to_owned(),
        providers: Some(vec!["ok".to_owned()]),
        log_file: Some(dir.join("calls.log")),
        env: vec![(
            "FAKE_FAIL_FILE".to_owned(),
            dir.join("refuse").display().to_string(),
        )],
        spawn_timeout: Duration::from_secs(4),
        idle_kill: idle,
        drain_max: Duration::from_millis(900),
        queue_max_wait: Duration::from_millis(2500),
        first_event_timeout: Duration::from_secs(2),
        inter_event_timeout: Duration::from_secs(2),
        concurrency: 4,
        line_cap: 64 * 1024,
    }
}

/// How many children the door started, from the fixture's own record.
fn spawn_count(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("calls.log.spawns"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("spawn "))
        .count()
}

async fn wait_for_state(door: &SidecarDoor, target: DoorState, cap: Duration) -> DoorState {
    let deadline = std::time::Instant::now() + cap;
    loop {
        let current = door.state();
        if current == target || std::time::Instant::now() >= deadline {
            return current;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn drain(stream: &mut CallStream) -> (Vec<SidecarEvent>, Option<DoorError>) {
    let mut events = Vec::new();
    let mut terminal = None;
    while let Some(item) = stream.next().await {
        match item {
            Ok(event) => events.push(event),
            Err(error) => {
                terminal = Some(error);
                break;
            }
        }
    }
    (events, terminal)
}

#[tokio::test]
async fn a_dead_door_brings_a_new_child_up_for_the_next_call() {
    let dir = fixture_dir("revive");
    let (door, _) = SidecarDoor::spawn(
        config(&dir, Duration::from_millis(150)),
        openbutler_daemon::logging::Logger::discarded(),
    )
    .await
    .expect("healthy boot");
    assert_eq!(spawn_count(&dir), 1);
    assert_eq!(
        wait_for_state(&door, DoorState::Dead, Duration::from_secs(5)).await,
        DoorState::Dead,
        "the idle window must have unloaded the child"
    );

    let mut call = door
        .call(Lane::Interactive, sidecar_call("revive", "ok"))
        .await
        .expect("a dead door must bring a child up, not time out");
    let (events, terminal) = drain(&mut call).await;
    assert!(
        terminal.is_none(),
        "the call must finish, not fail: {terminal:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, SidecarEvent::Finish { .. })),
        "the replacement child must answer the call"
    );
    assert_eq!(spawn_count(&dir), 2, "exactly one replacement");
}

#[tokio::test]
async fn concurrent_calls_after_a_death_start_one_child() {
    let dir = fixture_dir("stampede");
    let (door, _) = SidecarDoor::spawn(
        config(&dir, Duration::from_millis(150)),
        openbutler_daemon::logging::Logger::discarded(),
    )
    .await
    .expect("healthy boot");
    assert_eq!(
        wait_for_state(&door, DoorState::Dead, Duration::from_secs(5)).await,
        DoorState::Dead
    );

    let mut handles = Vec::new();
    for index in 0..10 {
        let door = door.clone();
        handles.push(tokio::spawn(async move {
            let mut stream = door
                .call(Lane::Interactive, sidecar_call(&format!("p{index}"), "ok"))
                .await?;
            let mut seen = 0;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(_) => seen += 1,
                    Err(error) => return Err(error),
                }
            }
            Ok::<usize, DoorError>(seen)
        }));
    }
    for handle in handles {
        let seen = handle.await.unwrap().expect("every call must be served");
        assert!(seen > 0);
    }
    assert_eq!(
        spawn_count(&dir),
        2,
        "ten waiting calls must start one child, not ten"
    );
}

#[tokio::test]
async fn a_child_that_cannot_start_fails_the_call_with_its_reason() {
    let dir = fixture_dir("refuses");
    let (door, _) = SidecarDoor::spawn(
        config(&dir, Duration::from_millis(150)),
        openbutler_daemon::logging::Logger::discarded(),
    )
    .await
    .expect("healthy boot");
    assert_eq!(
        wait_for_state(&door, DoorState::Dead, Duration::from_secs(5)).await,
        DoorState::Dead
    );

    std::fs::write(dir.join("refuse"), "1").unwrap();
    let error = door
        .call(Lane::Interactive, sidecar_call("refused", "ok"))
        .await
        .expect_err("a child that refuses to start must fail the call");
    match &error {
        DoorError::SpawnFailed(text) => {
            assert!(text.contains("refused to start"), "{text}");
            assert!(
                !text.contains("waited in the queue"),
                "the queue timeout would hide the cause: {text}"
            );
        }
        other => panic!("expected the spawn reason, got {other}"),
    }

    std::fs::remove_file(dir.join("refuse")).unwrap();
    let mut call = door
        .call(Lane::Interactive, sidecar_call("recovered", "ok"))
        .await
        .expect("the door must recover once the child can start");
    let (events, terminal) = drain(&mut call).await;
    assert!(terminal.is_none(), "{terminal:?}");
    assert!(!events.is_empty());
}

#[tokio::test]
async fn a_replacement_survives_the_old_childs_teardown() {
    let dir = fixture_dir("stale");
    let (door, _) = SidecarDoor::spawn(
        config(&dir, Duration::from_millis(150)),
        openbutler_daemon::logging::Logger::discarded(),
    )
    .await
    .expect("healthy boot");
    assert_eq!(
        wait_for_state(&door, DoorState::Dead, Duration::from_secs(5)).await,
        DoorState::Dead
    );

    let mut first = door
        .call(Lane::Interactive, sidecar_call("first", "ok"))
        .await
        .unwrap();
    let _ = drain(&mut first).await;
    assert_eq!(door.state(), DoorState::Ready);

    // Stay inside the idle window: the replacement must survive the old
    // child's teardown and serve the next call without a third spawn.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        door.state(),
        DoorState::Ready,
        "the old child's teardown marked the replacement dead"
    );
    let mut second = door
        .call(Lane::Interactive, sidecar_call("second", "ok"))
        .await
        .unwrap();
    let (_, terminal) = drain(&mut second).await;
    assert!(terminal.is_none(), "{terminal:?}");
    assert_eq!(spawn_count(&dir), 2, "no extra child was needed");
}

#[tokio::test]
async fn the_stderr_tail_is_kept_for_diagnosis() {
    let dir = fixture_dir("tail");
    let (door, _) = SidecarDoor::spawn(
        config(&dir, Duration::from_secs(3600)),
        openbutler_daemon::logging::Logger::discarded(),
    )
    .await
    .expect("healthy boot");

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut tail = door.last_stderr();
    while tail.is_none() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        tail = door.last_stderr();
    }
    let tail = tail.expect("the child's stderr must be kept, not thrown away");
    assert!(tail.contains("fake-sidecar up"), "{tail}");
}
