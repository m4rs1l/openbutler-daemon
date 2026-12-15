//! The shell run: spawn, streaming capture, process-group kill.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::ShellEnvironment;
use super::child_output;
use super::clean_output;
use super::resolve::{self, ResolvedShell};
use super::stop_requested;
use crate::tool_runtime::tool_output::{
    TOOL_OUTPUT_COMMAND_CHARS, ToolOutputWriter, tool_output_notice, tool_output_root_in,
};

/// Terminates everything the shell started, not just the shell — best
/// effort by design: a timeout must not be delayed by a process that
/// refuses to die.
fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        // The shell was spawned in its own process group, so its pid is
        // the group id.
        let _ = Command::new("kill")
            .args(["-9", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

struct StreamCapture {
    root: PathBuf,
    inline: String,
    truncated: bool,
    spill: Option<ToolOutputWriter>,
    spill_channel: Option<&'static str>,
    prefix_written: bool,
}

impl StreamCapture {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            inline: String::new(),
            truncated: false,
            spill: None,
            spill_channel: None,
            prefix_written: false,
        }
    }

    fn append(&mut self, text: &str, channel: &'static str, session: Option<&str>) {
        self.inline.push_str(text);
        let overflow = self.inline.chars().count() > TOOL_OUTPUT_COMMAND_CHARS;
        if overflow {
            self.truncated = true;
        }
        if overflow || self.spill.is_some() {
            if self.spill.is_none() {
                self.spill = ToolOutputWriter::open_at(&self.root, session, "shell").ok();
                if let Some(spill) = self.spill.as_mut() {
                    let buffered = std::mem::take(&mut self.inline);
                    spill.write(&format!(
                        "[{channel}]\n{}{}\n",
                        buffered,
                        if buffered.ends_with('\n') || buffered.is_empty() {
                            ""
                        } else {
                            "\n"
                        }
                    ));
                    self.spill_channel = Some(channel);
                    self.prefix_written = true;
                }
            }
            if let Some(spill) = self.spill.as_mut() {
                if self.spill_channel != Some(channel) {
                    spill.write(&format!("\n[{channel}]\n"));
                    self.spill_channel = Some(channel);
                }
                spill.write(text);
            }
        }
        if self.inline.chars().count() > TOOL_OUTPUT_COMMAND_CHARS {
            let kept: String = self
                .inline
                .chars()
                .take(TOOL_OUTPUT_COMMAND_CHARS)
                .collect();
            self.inline = kept;
        }
    }
}

fn spawn_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    capture: Arc<Mutex<StreamCapture>>,
    channel: &'static str,
    session: Option<String>,
    sink: Option<Arc<dyn crate::tool_call::OutputSink>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut pipe = match pipe {
            Some(pipe) => pipe,
            None => return,
        };
        let mut buffer = [0u8; 8192];
        // One decoder per pipe: UTF-8 with an incomplete tail carried
        // to the next read, and the child's ANSI code page the moment
        // a sequence is invalid (a Windows child writes its locale).
        let mut decoder = child_output::ChildOutput::new();
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let text = decoder.push(&buffer[..count]);
                    if let Some(sink) = &sink {
                        sink.on_output(&text);
                    }
                    if let Ok(mut capture) = capture.lock() {
                        capture.append(&text, channel, session.as_deref());
                    }
                }
                Err(_) => break,
            }
        }
        let tail = decoder.finish();
        if !tail.is_empty() {
            if let Some(sink) = &sink {
                sink.on_output(&tail);
            }
            if let Ok(mut capture) = capture.lock() {
                capture.append(&tail, channel, session.as_deref());
            }
        }
    })
}

/// The boundary wrap for one spawn: bwrap on Linux, Seatbelt on macOS,
/// the untouched spawn where the install has no native backend (which
/// is also the Windows path - MXC lands with its own task).
/// One shell run through Windows MXC (spec phase 5, the owner's
/// decision): the SDK owns the one-shot lifecycle - spawn, capture and
/// timeout - and answers the same result shape the local spawn does.
/// Network and UI stay omitted (denied by default, matching the other
/// backends); the state directory is never a granted path.
#[cfg(windows)]
fn run_shell_mxc(
    command: &str,
    cwd: &Path,
    env: &ShellEnvironment,
    timeout: Duration,
    shell: &ResolvedShell,
) -> Value {
    use mxc_sdk::v1::policy::{FilesystemPolicy, UiPolicy};
    use mxc_sdk::v1::{ContainerRequest, SpawnOptions, spawn};

    // The command line the sandboxed shell receives, built by the
    // same builder the operational probe uses — the probe mirrors
    // this run by construction, per (backend, shell) pair.
    let Some(cmdline) = crate::sandbox::native::mxc_window_commandline(
        &shell.executable,
        &shell.launcher_args,
        command,
    ) else {
        // Fail closed: the quoted MXC shape cannot carry a double
        // quote without altering the approved text, so the run is
        // refused instead of silently changed.
        let mut result = serde_json::Map::new();
        result.insert("status".into(), json!("failed"));
        result.insert("exitCode".into(), Value::Null);
        result.insert(
            "error".into(),
            json!(
                "MXC: the command contains a double quote, which the MXC command-line shape cannot carry without altering it; the run was refused rather than changed."
            ),
        );
        result.insert("stdout".into(), json!(""));
        result.insert("stderr".into(), json!(""));
        result.insert("truncated".into(), json!(false));
        return Value::Object(result);
    };

    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
    let mut request = ContainerRequest::new(cmdline);
    // The effective sandbox axis picks the grants: read-only binds
    // the workspace read-only and leaves only scratch writable;
    // workspace-write grants both roots (danger never reaches this
    // path — it spawns plain, below).
    request.filesystem = Some(
        if env.sandbox_mode == crate::settings::SandboxMode::ReadOnly {
            FilesystemPolicy {
                readwrite_paths: vec![env.scratch_root.display().to_string()],
                readonly_paths: vec![
                    env.workspace_root.display().to_string(),
                    format!("{system_root}\\System32"),
                ],
                denied_paths: Vec::new(),
                clear_policy_on_exit: None,
            }
        } else {
            FilesystemPolicy {
                readwrite_paths: vec![
                    env.workspace_root.display().to_string(),
                    env.scratch_root.display().to_string(),
                ],
                readonly_paths: vec![format!("{system_root}\\System32")],
                denied_paths: Vec::new(),
                clear_policy_on_exit: None,
            }
        },
    );
    // MXC refuses Win32-prefixed paths (\\?\): hand it the plain form.
    let working_directory = cwd.display().to_string();
    let working_directory = working_directory
        .strip_prefix(r"\\?\")
        .or_else(|| working_directory.strip_prefix(r"\\.\"))
        .unwrap_or(&working_directory)
        .to_owned();
    // Win32k must be reachable or USER32-importing workloads
    // (node, PowerShell) die at DLL initialization inside the
    // container (0xC0000142, measured). Clipboard and input
    // injection stay off by default.
    request.ui = Some(UiPolicy {
        disable: false,
        ..Default::default()
    });
    request.working_directory = Some(working_directory);
    // MXC requires these two; TEMP/TMP keep per-user files inside the
    // granted scratch tree.
    request.environment = Some(vec![
        ("SystemRoot".to_owned(), system_root),
        (
            "LOCALAPPDATA".to_owned(),
            env.scratch_root.display().to_string(),
        ),
        ("TEMP".to_owned(), env.scratch_root.display().to_string()),
        ("TMP".to_owned(), env.scratch_root.display().to_string()),
    ]);
    request.timeout_ms = Some(timeout.as_millis().min(u128::from(u32::MAX)) as u32);

    let mut result = serde_json::Map::new();
    // The cancellable spawn path (the executor's MXC runner shape):
    // reader threads stream decoded chunks into the capture buffers
    // and the live-output sink while the run is in flight; the poll
    // loop owns deadline and stop.
    let mut process = match spawn(request, SpawnOptions { telemetry: None }) {
        Ok(process) => process,
        Err(error) => {
            // A backend that cannot serve the request (host prep, tier,
            // policy): the honest failure, never a silent local spawn.
            result.insert("status".into(), json!("failed"));
            result.insert("exitCode".into(), Value::Null);
            result.insert("error".into(), json!(format!("MXC: {error}")));
            result.insert("stdout".into(), json!(""));
            result.insert("stderr".into(), json!(""));
            result.insert("truncated".into(), json!(false));
            return Value::Object(result);
        }
    };
    let stdout_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let stderr_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let pipes = [
        (process.take_stdout(), std::sync::Arc::clone(&stdout_buf)),
        (process.take_stderr(), std::sync::Arc::clone(&stderr_buf)),
    ];
    for (pipe, buf) in pipes {
        let Some(mut pipe) = pipe else { continue };
        let sink = env.output_sink.clone();
        let done = done_tx.clone();
        std::thread::spawn(move || {
            let mut decoder = child_output::ChildOutput::new();
            let mut buffer = [0u8; 8192];
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        let text = decoder.push(&buffer[..count]);
                        if !text.is_empty() {
                            if let Some(sink) = &sink {
                                sink.on_output(&text);
                            }
                            buf.lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push_str(&text);
                        }
                    }
                }
            }
            let tail = decoder.finish();
            if !tail.is_empty() {
                if let Some(sink) = &sink {
                    sink.on_output(&tail);
                }
                buf.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push_str(&tail);
            }
            let _ = done.send(());
        });
    }
    drop(done_tx);
    let deadline = std::time::Instant::now() + timeout;
    let mut timed_out = false;
    let mut stopped = false;
    let exit_code = loop {
        if crate::tools::shell::stop_requested(env.stop.as_ref()) && !stopped {
            stopped = true;
            let _ = process.kill();
        }
        if !stopped && !timed_out && std::time::Instant::now() >= deadline {
            timed_out = true;
            let _ = process.kill_for_timeout();
        }
        match process.try_wait() {
            Ok(Some(code)) => break Some(code),
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break None,
        }
    };
    // Readers end at pipe EOF; a survivor holding a pipe gets one
    // kill and a bounded wait, never an unbounded join.
    let _ = process.kill();
    for _ in 0..2 {
        if done_rx.recv_timeout(Duration::from_millis(300)).is_err() {
            let _ = process.kill();
        }
    }
    let stdout = stdout_buf
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let stderr = stderr_buf
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if stopped {
        result.insert("status".into(), json!("stopped"));
        result.insert(
            "error".into(),
            json!("The command was stopped by the user."),
        );
        result.insert("exitCode".into(), Value::Null);
    } else if timed_out {
        result.insert("status".into(), json!("timed_out"));
        result.insert(
            "error".into(),
            json!(format!(
                "Tool exceeded {} seconds. Cancellation was requested; inspect the target before retrying because external effects may be incomplete.",
                timeout.as_secs()
            )),
        );
        result.insert("exitCode".into(), Value::Null);
    } else {
        result.insert(
            "status".into(),
            json!(if exit_code == Some(0) {
                "completed"
            } else {
                "failed"
            }),
        );
        result.insert(
            "exitCode".into(),
            match exit_code {
                Some(code) => json!(code),
                None => Value::Null,
            },
        );
        result.insert("error".into(), Value::Null);
    }
    result.insert("stdout".into(), json!(clean_output(&stdout)));
    result.insert("stderr".into(), json!(clean_output(&stderr)));
    result.insert("truncated".into(), json!(false));
    Value::Object(result)
}

#[cfg(unix)]
fn wrap_spawn(
    executable: &str,
    arguments: Vec<String>,
    cwd: &std::path::Path,
    workspace_root: &std::path::Path,
    scratch_root: &std::path::Path,
    sandbox_mode: crate::settings::SandboxMode,
) -> (String, Vec<String>, std::path::PathBuf) {
    // The effective sandbox axis picks the wrap: danger-full-access
    // is the explicit choice of no boundary — plain spawn, the
    // probed backend notwithstanding. Read-only takes the
    // read-only bindings below; workspace-write is the probed wrap.
    if sandbox_mode == crate::settings::SandboxMode::DangerFullAccess {
        return (executable.to_owned(), arguments, cwd.to_path_buf());
    }
    // The boundary wrap (spec phase 5): wherever this machine probes
    // a native layer — whatever else the install carries — the shell
    // runs inside it: the granted roots bind, the state directory
    // never exists inside, namespaces are unshared. Without a layer
    // the spawn below is byte-identical to before (the product rule:
    // the agent's computer and the client's guard are independent
    // facts, 2026-12-10).
    use crate::sandbox::native::NativeSandbox;
    let backend = NativeSandbox::detect();
    if !backend.has_boundary() {
        return (executable.to_owned(), arguments, cwd.to_path_buf());
    }

    #[cfg(target_os = "linux")]
    if backend == NativeSandbox::Bwrap {
        let argv = if sandbox_mode == crate::settings::SandboxMode::ReadOnly {
            crate::sandbox::native::bwrap_readonly_shell_argv(
                executable,
                &arguments,
                cwd,
                workspace_root,
                scratch_root,
            )
        } else {
            crate::sandbox::native::bwrap_shell_argv(
                executable,
                &arguments,
                cwd,
                workspace_root,
                scratch_root,
            )
        };
        let sandbox_cwd = std::path::PathBuf::from(
            argv.iter()
                .position(|arg| arg == "--chdir")
                .and_then(|index| argv.get(index + 1))
                .cloned()
                .unwrap_or_else(|| workspace_root.to_string_lossy().into_owned()),
        );
        return ("bwrap".to_owned(), argv, sandbox_cwd);
    }

    #[cfg(target_os = "macos")]
    if backend == NativeSandbox::Seatbelt {
        let profile = if sandbox_mode == crate::settings::SandboxMode::ReadOnly {
            crate::sandbox::native::seatbelt_readonly_profile(workspace_root, scratch_root)
        } else {
            crate::sandbox::native::seatbelt_profile(workspace_root, scratch_root)
        };
        let argv = crate::sandbox::native::seatbelt_shell_argv(&profile, executable, &arguments);
        return ("sandbox-exec".to_owned(), argv, cwd.to_path_buf());
    }

    let _ = backend;
    (executable.to_owned(), arguments, cwd.to_path_buf())
}

/// The child shell's environment: an explicit allowlist, mirroring
/// the MXC path's construction. The daemon's own environment never
/// reaches a child shell wholesale — provider credentials are a
/// supported daemon configuration (catalog-declared env names),
/// and a full inherit would hand them to any model command that
/// prints its environment, auto-approved or not. PATH/HOME-class
/// locators pass through; temp roots point at the granted scratch
/// tree like MXC.
fn apply_child_env(builder: &mut Command, env: &ShellEnvironment) {
    builder.env_clear();
    for key in [
        "PATH",
        "PATHEXT",
        "COMSPEC",
        "HOME",
        "USERPROFILE",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TZ",
    ] {
        if let Ok(value) = std::env::var(key) {
            builder.env(key, value);
        }
    }
    #[cfg(windows)]
    {
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
        builder.env("SystemRoot", system_root);
        builder.env("LOCALAPPDATA", env.scratch_root.display().to_string());
    }
    let scratch = env.scratch_root.display().to_string();
    builder.env("TEMP", &scratch);
    builder.env("TMP", &scratch);
    builder.env("TMPDIR", &scratch);
}

pub(super) fn run_shell(
    command: &str,
    cwd: &Path,
    env: &ShellEnvironment,
    timeout: Duration,
) -> Value {
    // Defence in depth (spec: self-protected enforcement point 6): the
    // spawn itself refuses a state cwd, so a future caller that skips
    // the resolver still cannot land a process in the state set.
    if let Err(message) = crate::self_protected::refuse_state_path_in(&env.data_dir, cwd) {
        return json!({ "status": "error", "error": message });
    }
    let shell: ResolvedShell = match resolve::resolve_shell(env.command_shell.as_deref()) {
        Ok(shell) => shell,
        Err(error) => {
            return json!({
                "status": "failed",
                "exitCode": Value::Null,
                "stdout": "",
                "stderr": "",
                "error": format!("Shell configuration: {error}"),
                "truncated": false,
            });
        }
    };
    let mut arguments = shell.launcher_args.clone();
    arguments.push(command.to_owned());

    // The boundary wrap (spec phase 5): on an install with a native
    // backend the shell runs inside it - the granted roots bind, the
    // state directory never exists inside, namespaces are unshared.
    // Without a backend the spawn below is byte-identical to before.
    #[cfg(unix)]
    let (program, arguments, spawn_cwd) = wrap_spawn(
        &shell.executable,
        arguments,
        cwd,
        &env.workspace_root,
        &env.scratch_root,
        env.sandbox_mode,
    );
    #[cfg(windows)]
    let (program, arguments, spawn_cwd) = {
        use crate::sandbox::native::NativeSandbox;
        let mxc_probe_line = crate::sandbox::native::mxc_window_commandline(
            &shell.executable,
            &shell.launcher_args,
            "exit 0",
        );
        // Danger-full-access is the explicit choice of no boundary:
        // the MXC wrap is skipped entirely and the plain spawn below
        // runs. Read-only and workspace-write both enter MXC when
        // this (backend, shell) pair demonstrably spawns; on a host
        // without the backend the plain spawn is the honest
        // no-boundary shape the gate already accounts for.
        if env.sandbox_mode != crate::settings::SandboxMode::DangerFullAccess
            && NativeSandbox::detect() == NativeSandbox::Mxc
            && mxc_probe_line
                .as_deref()
                .is_some_and(crate::sandbox::native::mxc_operational_for)
        {
            // MXC owns the whole one-shot lifecycle (spawn, capture,
            // timeout): the shell never reaches Command::spawn.
            return run_shell_mxc(command, cwd, env, timeout, &shell);
        }
        (shell.executable.clone(), arguments, cwd.to_path_buf())
    };

    let mut command_builder = Command::new(&program);
    command_builder
        .args(&arguments)
        .current_dir(spawn_cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_child_env(&mut command_builder, env);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Never flash a console window for a background tool call.
        command_builder.creation_flags(0x0800_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group so a stop can signal the whole group.
        command_builder.process_group(0);
    }

    let mut child = match command_builder.spawn() {
        Ok(child) => child,
        Err(error) => {
            return json!({
                "status": "failed",
                "exitCode": Value::Null,
                "stdout": "",
                "stderr": "",
                "error": error.to_string(),
                "truncated": false,
            });
        }
    };
    let pid = child.id();

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let session = env.session_id.clone();
    // Spill files and the retention sweep that runs when one closes both
    // work on this directory, so it must be the dedicated one: the data
    // directory itself holds settings, tokens and schedules.
    let spill_root = tool_output_root_in(&env.data_dir);
    let stdout_capture = Arc::new(Mutex::new(StreamCapture::new(spill_root.clone())));
    let stderr_capture = Arc::new(Mutex::new(StreamCapture::new(spill_root)));
    let readers = [
        spawn_reader(
            stdout_pipe,
            Arc::clone(&stdout_capture),
            "stdout",
            session.clone(),
            env.output_sink.clone(),
        ),
        spawn_reader(
            stderr_pipe,
            Arc::clone(&stderr_capture),
            "stderr",
            session,
            env.output_sink.clone(),
        ),
    ];

    // One absolute deadline for the whole tree.
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut interrupted = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                // The owner's stop reaches a running command: the tree is
                // killed where it stands and the result names the
                // interruption instead of waiting out the deadline.
                if stop_requested(env.stop.as_ref()) {
                    interrupted = true;
                    kill_process_tree(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_process_tree(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.wait();
                break None;
            }
        }
    };
    for reader in readers {
        let _ = reader.join();
    }

    let mut stdout = stdout_capture.lock().unwrap_or_else(|p| p.into_inner());
    let mut stderr = stderr_capture.lock().unwrap_or_else(|p| p.into_inner());
    let mut result = serde_json::Map::new();
    if interrupted {
        result.insert("status".into(), json!("stopped"));
        result.insert(
            "error".into(),
            json!("The command was stopped by the user."),
        );
        result.insert("exitCode".into(), Value::Null);
    } else if timed_out {
        result.insert("status".into(), json!("timed_out"));
        result.insert(
            "error".into(),
            json!(format!(
                "Tool exceeded {} seconds. Cancellation was requested; inspect the target before retrying because external effects may be incomplete.",
                timeout.as_secs()
            )),
        );
        result.insert("exitCode".into(), Value::Null);
    } else {
        let code = status.and_then(|status| status.code());
        result.insert(
            "status".into(),
            json!(if code == Some(0) {
                "completed"
            } else {
                "failed"
            }),
        );
        result.insert(
            "exitCode".into(),
            match code {
                Some(code) => json!(code),
                None => Value::Null,
            },
        );
        result.insert("error".into(), Value::Null);
    }
    result.insert("stdout".into(), json!(clean_output(&stdout.inline)));
    result.insert("stderr".into(), json!(clean_output(&stderr.inline)));
    result.insert(
        "truncated".into(),
        json!(stdout.truncated || stderr.truncated),
    );

    let spill = stdout
        .spill
        .as_mut()
        .map(|writer| writer.close())
        .or_else(|| stderr.spill.as_mut().map(|writer| writer.close()));
    if let Some((path, saved_chars, dropped_chars)) = spill {
        let total = stdout.inline.chars().count() + stderr.inline.chars().count() + saved_chars;
        result.insert("spilledTo".into(), json!(path.display().to_string()));
        result.insert(
            "note".into(),
            json!(tool_output_notice(&path, total, dropped_chars)),
        );
    }
    Value::Object(result)
}
