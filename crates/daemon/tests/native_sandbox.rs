//! The native boundary backend and its honest label (spec:
//! "Deployment shapes and boundary backends" + the honesty rule):
//! a missing binary, a too-old Windows build or a failed probe answers
//! ApprovalGated - only a real backend may render "sandboxed".
#![allow(clippy::unwrap_used, clippy::expect_used)]

use openbutler_daemon::sandbox::native::{NativeSandbox, Probe};
use std::path::Path;

/// A probe table the tests drive: every platform row is decided here,
/// never by the real machine.
fn probes(bwrap: bool, seatbelt: bool, windows_build: Option<u32>) -> Probe {
    Probe {
        bwrap_available: bwrap,
        seatbelt_available: seatbelt,
        windows_build,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_detects_bwrap_and_falls_back_honestly() {
    assert_eq!(
        NativeSandbox::detect_with(&probes(true, false, None)),
        NativeSandbox::Bwrap
    );
    assert_eq!(
        NativeSandbox::detect_with(&probes(false, false, None)),
        NativeSandbox::ApprovalGated,
        "no bwrap means approval-gated, never a claimed sandbox"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn macos_detects_seatbelt_and_falls_back_honestly() {
    assert_eq!(
        NativeSandbox::detect_with(&probes(false, true, None)),
        NativeSandbox::Seatbelt
    );
    assert_eq!(
        NativeSandbox::detect_with(&probes(false, false, None)),
        NativeSandbox::ApprovalGated
    );
}

#[cfg(target_os = "windows")]
#[test]
fn windows_requires_the_mxc_build_gate() {
    // The owner's line: MXC first on 26100.9278+; below that the
    // install stays approval-gated.
    assert_eq!(
        NativeSandbox::detect_with(&probes(false, false, Some(26300))),
        NativeSandbox::Mxc
    );
    assert_eq!(
        NativeSandbox::detect_with(&probes(false, false, Some(22631))),
        NativeSandbox::ApprovalGated,
        "an older build is approval-gated, never MXC"
    );
    assert_eq!(
        NativeSandbox::detect_with(&probes(false, false, None)),
        NativeSandbox::ApprovalGated,
        "an unreadable build number is approval-gated"
    );
}

/// The label is the honesty rule made executable (spec strings).
#[test]
fn only_a_real_backend_renders_the_sandbox_label() {
    assert_eq!(NativeSandbox::Bwrap.user_label(), "OS-protected");
    assert_eq!(NativeSandbox::Seatbelt.user_label(), "OS-protected");
    assert_eq!(NativeSandbox::Mxc.user_label(), "OS-protected");
    assert_eq!(
        NativeSandbox::ApprovalGated.user_label(),
        "Agent's area (approval required)"
    );
}

/// Every backend answers whether it is a real boundary: the label and
/// the gate read the same fact, never two.
#[test]
fn has_boundary_matches_the_label() {
    for backend in [
        NativeSandbox::Bwrap,
        NativeSandbox::Seatbelt,
        NativeSandbox::Mxc,
    ] {
        assert!(backend.has_boundary(), "{backend:?}");
        assert_eq!(backend.user_label(), "OS-protected");
    }
    assert!(!NativeSandbox::ApprovalGated.has_boundary());
    assert_eq!(
        NativeSandbox::ApprovalGated.user_label(),
        "Agent's area (approval required)"
    );
}

/// The feature setting owns the container option: the tool schema
/// offers `container` only with the agent computer on, so no call can
/// ever ask for a computer that does not exist - there is nothing to
/// fall back from.
#[test]
fn the_host_enum_follows_the_feature_setting() {
    use openbutler_daemon::tool_runtime::execution::host_property_in;

    let dir = std::env::temp_dir().join(format!("ob-host-enum-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let hosts = |dir: &Path| -> Vec<String> {
        host_property_in(dir)["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(hosts(&dir), ["client"], "absent setting: no container");

    std::fs::write(dir.join("settings.yaml"), "daemon:\n  agentSandbox: true\n").unwrap();
    assert_eq!(
        hosts(&dir),
        ["client", "container"],
        "feature on: container offered"
    );

    std::fs::write(
        dir.join("settings.yaml"),
        "daemon:\n  agentSandbox: false\n",
    )
    .unwrap();
    assert_eq!(hosts(&dir), ["client"], "feature off: no container");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The Seatbelt profile is pure, so it pins on every platform: the
/// deny-default header, the granted roots read-write, and no network
/// rule (matching bwrap's unshare-all and docker's network-off rule).
#[test]
fn the_seatbelt_profile_grants_only_the_roots() {
    use openbutler_daemon::sandbox::native::{seatbelt_profile, seatbelt_shell_argv};

    let profile = seatbelt_profile(Path::new("/Users/u/proj"), Path::new("/tmp/ob-scratch"));
    assert!(
        profile.starts_with("(version 1)\n(deny default)"),
        "{profile}"
    );
    assert!(
        profile.contains(r#"(subpath "/Users/u/proj")"#),
        "{profile}"
    );
    assert!(
        profile.contains(r#"(subpath "/tmp/ob-scratch")"#),
        "{profile}"
    );
    assert!(
        !profile.contains("network-outbound"),
        "no network rule: the sandbox stays offline like bwrap --unshare-all"
    );
    // System reads cover the whole /usr tree (the bwrap ro-bind
    // parity) plus the package-manager prefixes where user tools
    // actually live on macOS; an enumerated subpath list silently
    // starved /opt/homebrew binaries (node) under the sandbox.
    assert!(profile.contains(r#"(subpath "/usr")"#), "{profile}");
    assert!(
        profile.contains(r#"(subpath "/opt/homebrew")"#),
        "{profile}"
    );
    // The state directory never appears.
    assert!(
        !profile.contains("/var/lib/openbutler"),
        "no state path in the profile"
    );

    let argv = seatbelt_shell_argv(
        &profile,
        "/bin/sh",
        &["-c".to_owned(), "echo hi".to_owned()],
    );
    assert_eq!(argv[0], "-p");
    assert_eq!(argv[1], profile);
    assert_eq!(&argv[2..], ["/bin/sh", "-c", "echo hi"]);
}

/// The read-only Seatbelt variant: the workspace allow is read-only
/// (deny-write by omission under deny-default), scratch stays
/// read-write, and the baseline is unchanged.
#[test]
fn the_readonly_seatbelt_profile_never_writes_the_workspace() {
    use openbutler_daemon::sandbox::native::{seatbelt_profile, seatbelt_readonly_profile};

    let profile =
        seatbelt_readonly_profile(Path::new("/Users/u/proj"), Path::new("/tmp/ob-scratch"));
    assert!(
        profile.contains("(allow file-read*\n (subpath \"/Users/u/proj\"))"),
        "workspace is read-only: {profile}"
    );
    assert!(
        !profile.contains("(allow file-read* file-write*\n (subpath \"/Users/u/proj\"))"),
        "no write allow on the workspace: {profile}"
    );
    assert!(
        profile.contains("(allow file-read* file-write*\n (subpath \"/tmp/ob-scratch\"))"),
        "scratch stays writable: {profile}"
    );
    // The writable profile keeps both roots read-write (unchanged).
    let writable = seatbelt_profile(Path::new("/Users/u/proj"), Path::new("/tmp/ob-scratch"));
    assert!(
        writable.contains("(allow file-read* file-write*\n (subpath \"/Users/u/proj\"))"),
        "{writable}"
    );
}

/// Review Focus 4: the wrap adds a layer, it never bypasses the
/// pipeline gates - a state cwd is refused before any backend (local,
/// bwrap, Seatbelt or MXC) sees the command.
#[test]
fn the_wrapped_path_still_refuses_a_state_cwd() {
    use openbutler_daemon::tools::shell::{ShellEnvironment, run};
    use serde_json::json;

    let data = std::env::temp_dir().join("gate-survival-state");
    let workspace = std::env::temp_dir().join("gate-survival-workspace");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    let env = ShellEnvironment {
        workspace_root: workspace.clone(),
        scratch_root: std::env::temp_dir().join("gate-survival-scratch"),
        command_shell: None,
        session_id: None,
        data_dir: data.clone(),
        stop: None,
        output_sink: None,
        sandbox_mode: openbutler_daemon::settings::SandboxMode::WorkspaceWrite,
    };
    // The state directory itself as cwd: refused before any spawn.
    let result = run(
        &json!({ "command": "echo hi", "cwd": data.display().to_string() }),
        &env,
        None,
        None,
    );
    assert_eq!(
        result["status"], "error",
        "the gate runs before the wrap: {result}"
    );
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&workspace);
}
#[tokio::test]
async fn a_native_install_refuses_container_calls_without_probing() {
    use openbutler_daemon::tool_runtime::execution::{ExecutionHost, resolve_for};

    // The test machine's marker file is absent (or the CI runner has
    // no docker shape), so the refusal must come from the shape rule.
    let error = resolve_for(
        ExecutionHost::Container,
        "alice",
        &openbutler_daemon::logging::Logger::discarded(),
    )
    .err()
    .expect("a non-docker install must refuse the container host");
    assert_eq!(
        error.to_string(),
        "The container execution backend is not available on this host yet."
    );
}

/// Regression (security hunt): a workspace path containing a quote
/// and a newline must not inject extra SBPL rules into the profile
/// (last-match-wins would then grant e.g. the whole filesystem).
/// The profile is a pure function, so the injection is provable on
/// any platform by counting rules against the benign profile.
#[test]
fn a_quote_bearing_path_cannot_inject_seatbelt_rules() {
    use openbutler_daemon::sandbox::native::seatbelt_profile;

    let benign = seatbelt_profile(Path::new("/Users/u/proj"), Path::new("/tmp/ob-scratch"));
    let hostile = Path::new("/tmp/a\")\n(allow file-read* (subpath \"/");
    let profile = seatbelt_profile(hostile, Path::new("/tmp/ob-scratch"));
    let rules = |text: &str| {
        text.lines()
            .filter(|line| line.starts_with("(allow "))
            .count()
    };
    assert_eq!(
        rules(&profile),
        rules(&benign),
        "a crafted path adds no rules: {profile}"
    );
}

#[cfg(windows)]
#[test]
fn mxc_commandline_refuses_quotes_instead_of_stripping_them() {
    use openbutler_daemon::sandbox::native::mxc_window_commandline;
    let flags = vec!["/d".to_owned(), "/c".to_owned()];
    assert_eq!(
        mxc_window_commandline("cmd.exe", &flags, "echo hi").as_deref(),
        Some("\"cmd.exe\" \"/d\" \"/c\" \"echo hi\"")
    );
    assert_eq!(
        mxc_window_commandline("cmd.exe", &flags, "echo \"hi\""),
        None,
        "a quoted command is refused, never silently altered"
    );
    assert_eq!(
        mxc_window_commandline("cmd\".exe", &flags, "echo hi"),
        None,
        "a quoted executable is refused too"
    );
}
