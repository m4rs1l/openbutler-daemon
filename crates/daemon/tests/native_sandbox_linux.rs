//! The bwrap wrap for the plain install (spec phase 5): the argv is
//! pinned golden on every platform, and where bubblewrap is installed
//! the sandbox itself proves the state directory does not exist inside.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use openbutler_daemon::sandbox::native::{bwrap_readonly_shell_argv, bwrap_shell_argv};
use std::path::{Path, PathBuf};

fn argv(cwd: &Path, workspace: &Path, scratch: &Path) -> Vec<String> {
    bwrap_shell_argv(
        "/bin/sh",
        &["-c".to_owned(), "echo hi".to_owned()],
        cwd,
        workspace,
        scratch,
    )
}

#[test]
fn the_wrapped_argv_is_pinned() {
    let workspace = PathBuf::from("/home/u/project");
    let scratch = PathBuf::from("/tmp/openbutler/scratch");
    let result = argv(&workspace, &workspace, &scratch);

    // The granted roots bind at their host paths — the same shape
    // MXC grants and Seatbelt allows, because translated commands
    // carry absolute host paths; the state directory is never listed.
    assert!(
        result
            .windows(3)
            .any(|w| w == ["--bind-try", "/home/u/project", "/home/u/project"]),
        "{result:?}"
    );
    assert!(
        result.windows(3).any(|w| w
            == [
                "--bind-try",
                "/tmp/openbutler/scratch",
                "/tmp/openbutler/scratch"
            ]),
        "{result:?}"
    );
    assert!(
        !result.iter().any(|arg| arg.contains("/var/lib/openbutler")),
        "no state path ever enters the sandbox: {result:?}"
    );
    // The boundary itself: namespaces unshared (network off, matching
    // the docker rule) and the child dies with its parent.
    assert!(result.contains(&"--unshare-all".to_owned()), "{result:?}");
    assert!(
        result.contains(&"--die-with-parent".to_owned()),
        "{result:?}"
    );
    // The command tail survives.
    let tail = &result[result.len() - 3..];
    assert_eq!(tail, ["/bin/sh", "-c", "echo hi"]);
}

#[test]
fn the_readonly_argv_binds_the_workspace_read_only() {
    let workspace = PathBuf::from("/home/u/project");
    let scratch = PathBuf::from("/tmp/openbutler/scratch");
    let result = bwrap_readonly_shell_argv(
        "/bin/sh",
        &["-c".to_owned(), "echo hi".to_owned()],
        &workspace,
        &workspace,
        &scratch,
    );
    // The workspace binds read-only; scratch stays writable.
    assert!(
        result
            .windows(3)
            .any(|w| w == ["--ro-bind", "/home/u/project", "/home/u/project"]),
        "{result:?}"
    );
    assert!(
        result.windows(3).any(|w| w
            == [
                "--bind-try",
                "/tmp/openbutler/scratch",
                "/tmp/openbutler/scratch"
            ]),
        "scratch stays writable: {result:?}"
    );
    assert!(
        !result
            .windows(3)
            .any(|w| w == ["--bind-try", "/home/u/project", "/home/u/project"]),
        "the workspace is never writable here: {result:?}"
    );
}

#[test]
fn the_cwd_maps_into_the_sandbox() {
    let workspace = PathBuf::from("/home/u/project");
    let scratch = PathBuf::from("/tmp/scratch");

    let inside_workspace = argv(&workspace.join("src"), &workspace, &scratch);
    let chdir = inside_workspace
        .iter()
        .position(|arg| arg == "--chdir")
        .expect("chdir flag");
    assert_eq!(inside_workspace[chdir + 1], "/home/u/project/src");

    let inside_scratch = argv(&scratch.join("run-1"), &workspace, &scratch);
    let chdir = inside_scratch
        .iter()
        .position(|arg| arg == "--chdir")
        .expect("chdir flag");
    assert_eq!(inside_scratch[chdir + 1], "/tmp/scratch/run-1");

    // A path the scope gate already refused falls back to the
    // workspace root, never a host path outside the granted roots.
    let outside = argv(Path::new("/etc"), &workspace, &scratch);
    let chdir = outside.iter().position(|arg| arg == "--chdir").unwrap();
    assert_eq!(outside[chdir + 1], "/home/u/project");
}

/// The real boundary where bubblewrap is installed (CI Linux): the
/// state directory does not exist inside, and the workspace does.
#[cfg(unix)]
#[test]
fn the_real_sandbox_hides_the_state_and_shows_the_workspace() {
    if !openbutler_daemon::sandbox::native::NativeSandbox::detect().has_boundary()
        || openbutler_daemon::sandbox::native::NativeSandbox::detect()
            != openbutler_daemon::sandbox::native::NativeSandbox::Bwrap
    {
        eprintln!("skipped: bwrap is not installed on this machine");
        return;
    }
    // Installed is not runnable: runners that restrict unprivileged
    // user namespaces (Ubuntu's apparmor userns confinement, nested
    // containers) refuse bwrap outright. Probe once - an unrunnable
    // bwrap proves nothing about the argv this test pins.
    let probe = std::process::Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "true"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if !probe.is_ok_and(|status| status.success()) {
        eprintln!("skipped: bwrap cannot run on this machine (user namespaces restricted)");
        return;
    }
    let workspace = std::env::temp_dir().join("bwrap-test-workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::write(workspace.join("visible.txt"), "here").expect("file");
    let state = std::env::temp_dir().join("bwrap-test-state");
    std::fs::create_dir_all(&state).expect("state");
    std::fs::write(state.join("secret.txt"), "hidden").expect("file");

    // `show` takes the path as the sandbox sees it: granted roots
    // bind at their host paths, while the state dir keeps its host
    // path too but is never bound (hidden behind /tmp's tmpfs).
    let show = |sandbox_path: &str| -> String {
        let argv = bwrap_shell_argv(
            "/bin/sh",
            &[
                "-c".to_owned(),
                format!("cat {sandbox_path} 2>/dev/null || echo ABSENT"),
            ],
            &workspace,
            &workspace,
            &std::env::temp_dir().join("bwrap-test-scratch"),
        );
        let output = std::process::Command::new("bwrap")
            .args(&argv)
            .output()
            .expect("bwrap runs");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };

    assert_eq!(
        show(&workspace.join("visible.txt").display().to_string()),
        "here",
        "the workspace shows at its host path"
    );
    assert_eq!(
        show(&state.join("secret.txt").display().to_string()),
        "ABSENT",
        "the state directory does not exist inside the sandbox"
    );

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&state);
}
