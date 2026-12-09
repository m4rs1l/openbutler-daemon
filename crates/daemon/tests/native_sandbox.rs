//! The native boundary backend and its honest label (spec:
//! "Deployment shapes and boundary backends" + the honesty rule):
//! a missing binary, a too-old Windows build or a failed probe answers
//! ApprovalGated - only a real backend may render "sandboxed".
#![allow(clippy::unwrap_used, clippy::expect_used)]

use openbutler_daemon::sandbox::native::{NativeSandbox, Probe};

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
    assert_eq!(NativeSandbox::Bwrap.user_label(), "Agent's sandbox");
    assert_eq!(NativeSandbox::Seatbelt.user_label(), "Agent's sandbox");
    assert_eq!(NativeSandbox::Mxc.user_label(), "Agent's sandbox");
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
        assert_eq!(backend.user_label(), "Agent's sandbox");
    }
    assert!(!NativeSandbox::ApprovalGated.has_boundary());
    assert_eq!(
        NativeSandbox::ApprovalGated.user_label(),
        "Agent's area (approval required)"
    );
}

/// The install shape owns the container option (spec: the install
/// chooses the backend): the tool schema offers `container` only on a
/// docker install, so no call can ever ask for a boundary that does
/// not exist - there is nothing to fall back from.
#[test]
fn the_host_enum_follows_the_install_shape() {
    use openbutler_daemon::sandbox::InstallShape;

    // The enum is derived from the shape decision; pin the rule that
    // maps shape -> allowed hosts without touching the machine's
    // marker file.
    let hosts_for = |shape: InstallShape| -> Vec<&'static str> {
        if shape.has_container() {
            vec!["client", "container"]
        } else {
            vec!["client"]
        }
    };
    assert_eq!(hosts_for(InstallShape::Docker), ["client", "container"]);
    assert_eq!(hosts_for(InstallShape::Native), ["client"]);
    assert_eq!(hosts_for(InstallShape::Approval), ["client"]);
}

/// The container backend refuses on a non-docker install without ever
/// touching docker: the shape decides, the probe never runs.
#[tokio::test]
async fn a_native_install_refuses_container_calls_without_probing() {
    use openbutler_daemon::tool_runtime::execution::{ExecutionHost, resolve_for};

    // The test machine's marker file is absent (or the CI runner has
    // no docker shape), so the refusal must come from the shape rule.
    let error = resolve_for(ExecutionHost::Container, "alice")
        .err()
        .expect("a non-docker install must refuse the container host");
    assert_eq!(
        error.to_string(),
        "The container execution backend is not available on this host yet."
    );
}
