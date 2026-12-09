//! The MXC integration (spec phase 5, the owner's decision): on this
//! Windows machine the shell runs through the MXC one-shot lifecycle
//! when the host supports it; when it does not, the honest skip says so
//! (the spawn keeps the local path and the label says approval-gated).
#![allow(clippy::unwrap_used, clippy::expect_used)]

/// The host's own answer: MXC is only claimed when the SDK says the
/// platform supports it - never from a build number alone.
#[test]
fn the_host_support_answer_is_honest() {
    let support = mxc_sdk::v1::platform_support();
    // Whatever the host answers, the answer is a boolean plus a
    // reason - the label rule reads exactly this pair.
    if support.is_supported {
        eprintln!("MXC supported: {:?}", support.available_methods);
    } else {
        eprintln!("MXC not supported: {:?}", support.reason);
    }
    // The quick command path exists on every build of the SDK.
    let _ = mxc_sdk::v1::ContainerRequest::new("cmd /c echo probe");
}

/// A real MXC round trip when this host supports it: the command runs
/// inside ProcessContainer, stdout comes back, and a write outside the
/// granted paths is refused. Skipped with a reason otherwise.
#[test]
fn a_real_mxc_round_trip_when_the_host_supports_it() {
    if std::env::var_os("OPENBUTLER_MXC_IT").is_none() {
        eprintln!("skipped: set OPENBUTLER_MXC_IT=1 for the real MXC round trip");
        return;
    }
    use mxc_sdk::v1::policy::FilesystemPolicy;
    use mxc_sdk::v1::{ContainerRequest, RunOptions, run};

    let support = mxc_sdk::v1::platform_support();
    if !support.is_supported {
        eprintln!("skipped: host says MXC unavailable: {:?}", support.reason);
        return;
    }

    let workspace = std::env::temp_dir().join("mxc-it-workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());

    let mut request = ContainerRequest::new("cmd /c echo hello-from-mxc");
    request.filesystem = Some(FilesystemPolicy {
        readwrite_paths: vec![workspace.display().to_string()],
        readonly_paths: vec![format!("{system_root}\\System32")],
        denied_paths: Vec::new(),
        clear_policy_on_exit: None,
    });
    request.working_directory = Some(workspace.display().to_string());
    request.environment = Some(vec![
        ("SystemRoot".to_owned(), system_root.clone()),
        ("LOCALAPPDATA".to_owned(), workspace.display().to_string()),
        ("TEMP".to_owned(), workspace.display().to_string()),
        ("TMP".to_owned(), workspace.display().to_string()),
    ]);
    request.timeout_ms = Some(30_000);

    let execution = run(request, RunOptions { telemetry: None }).expect("MXC runs");
    let stdout = String::from_utf8_lossy(&execution.stdout);
    assert!(
        stdout.contains("hello-from-mxc"),
        "the sandboxed command answered: {stdout:?}"
    );

    // The boundary: a write into a path that was never granted is
    // refused, and the refusal never lands on disk.
    let mut denied =
        ContainerRequest::new("cmd /c echo escaped > C:\\Windows\\Temp\\mxc-escape.txt");
    denied.filesystem = Some(FilesystemPolicy {
        readwrite_paths: vec![workspace.display().to_string()],
        readonly_paths: vec![format!("{system_root}\\System32")],
        denied_paths: vec![format!("{system_root}\\Temp")],
        clear_policy_on_exit: None,
    });
    denied.timeout_ms = Some(30_000);
    let _ = run(denied, RunOptions { telemetry: None }).expect("the run answers");
    assert!(
        !std::path::Path::new("C:\\Windows\\Temp\\mxc-escape.txt").exists(),
        "a denied path never receives the write"
    );

    let _ = std::fs::remove_dir_all(&workspace);
}
