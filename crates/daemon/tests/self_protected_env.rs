//! The environment leg of the self-protected set, proven in a child
//! process: `OPENBUTLER_DATA_DIR` moves `config::data_dir()`, and the
//! refusal must move with it. In-process `set_var` is off the table
//! (edition 2024 makes it unsafe; the workspace forbids unsafe code and
//! parallel tests read the same environment), so the test re-executes
//! itself with the override set. The marker - not the target variable -
//! picks the leg: this machine's shell may already carry
//! `OPENBUTLER_DATA_DIR`, and the parent leg must still run here.
#![allow(clippy::unwrap_used, clippy::expect_used)]

const CHILD_MARKER: &str = "OB_SELF_PROTECTED_ENV_CHILD";

#[test]
fn the_set_follows_the_data_dir_env_override() {
    // The child leg: spawned with the marker and the override, so the
    // configured data directory must now be state.
    if std::env::var_os(CHILD_MARKER).is_some() {
        let dir = std::env::var("OPENBUTLER_DATA_DIR").expect("the override rides along");
        let path = std::path::Path::new(&dir);
        assert!(
            openbutler_daemon::self_protected::is_state_path(path),
            "the refusal moved with the override"
        );
        assert!(
            openbutler_daemon::self_protected::refuse_state_path(&path.join("keys.json")).is_err(),
            "files under the override are state too"
        );
        return;
    }

    // The parent leg: re-run this single test in a fresh process that
    // carries the marker and a fresh override, and trust its exit status.
    let dir = std::env::temp_dir().join(format!(
        "ob-test-sp-env-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("dir");
    let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .arg("the_set_follows_the_data_dir_env_override")
        .arg("--exact")
        .arg("--nocapture")
        .env("OPENBUTLER_DATA_DIR", &dir)
        .env(CHILD_MARKER, "1")
        .status()
        .expect("spawn the child");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        status.success(),
        "the child must prove the override moves the set"
    );
}
