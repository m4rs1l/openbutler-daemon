//! The outside whitelist: an exception list for the outside layer only
//! (spec: "Whitelist last" - it never carries the boundary). The
//! matcher is precise path-component matching, never a substring
//! trick, and an empty list matches nothing.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use openbutler_daemon::outside_whitelist::is_whitelisted;
use std::path::Path;

#[test]
fn exact_and_child_paths_match() {
    let entries = ["/home/u/project".to_owned()];
    assert!(is_whitelisted(Path::new("/home/u/project"), &entries));
    assert!(is_whitelisted(Path::new("/home/u/project/src"), &entries));
    // A trailing separator on the entry is the same folder.
    let with_slash = ["/home/u/project/".to_owned()];
    assert!(is_whitelisted(
        Path::new("/home/u/project/src"),
        &with_slash
    ));
}

#[test]
fn near_misses_never_match() {
    let entries = ["/home/u/project".to_owned()];
    // Sibling with a shared prefix: component matching, not substrings.
    assert!(!is_whitelisted(Path::new("/home/u/project-evil"), &entries));
    assert!(!is_whitelisted(Path::new("/home/u/project2"), &entries));
    assert!(!is_whitelisted(Path::new("/home/u"), &entries));
    assert!(!is_whitelisted(Path::new("/etc"), &entries));
}

#[test]
fn traversal_collapses_before_matching() {
    let entries = ["/home/u/project".to_owned()];
    assert!(is_whitelisted(
        Path::new("/home/u/project/../project/src"),
        &entries
    ));
    assert!(!is_whitelisted(
        Path::new("/home/u/project/../other"),
        &entries
    ));
}

#[test]
fn an_empty_list_matches_nothing() {
    let entries: Vec<String> = Vec::new();
    assert!(!is_whitelisted(Path::new("/home/u/project"), &entries));
    assert!(!is_whitelisted(Path::new("/"), &entries));
}

/// The write door's validation: absolute non-empty entries, null
/// clears, and every wrong shape refuses by naming the field.
#[test]
fn the_write_door_validates_the_list() {
    use openbutler_daemon::settings::trusted_paths::parse_paths;
    use serde_json::json;

    let good = json!({ "paths": ["/home/u/project", "/var/data"] });
    let map = good.as_object().unwrap().clone();
    assert_eq!(
        parse_paths(&map).expect("valid list"),
        vec!["/home/u/project".to_owned(), "/var/data".to_owned()]
    );

    let cleared = json!({ "paths": null });
    assert_eq!(
        parse_paths(cleared.as_object().unwrap()).expect("null clears"),
        Vec::<String>::new()
    );

    for (bad, expected) in [
        (json!({}), "paths must be a list"),
        (json!({ "paths": "/home/u" }), "paths must be a list"),
        (json!({ "paths": ["/ok", ""] }), "non-empty"),
        (json!({ "paths": ["relative/path"] }), "absolute"),
        (json!({ "paths": [42] }), "paths must be a list"),
    ] {
        let error = parse_paths(bad.as_object().unwrap()).expect_err("refused");
        assert!(error.contains(expected), "{error} (wanted {expected})");
    }
}

/// The gate reads the whitelist only for an outside shell call, and
/// only to skip the prompt: a refusal (State) and a foreign path still
/// ask, and an empty list is today's behaviour byte-for-byte.
#[test]
fn the_whitelist_skips_only_the_outside_prompt() {
    use openbutler_daemon::settings::ApprovalMode;
    use openbutler_daemon::tool_runtime::execution::ExecutionHost;
    use openbutler_daemon::tool_runtime::pipeline::{
        GateDecision, ToolCallContext, ToolDefinition, assess,
    };
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    let workspace = std::env::temp_dir().join("wl-gate-ws");
    let scratch = std::env::temp_dir().join("wl-gate-scratch");
    let data = std::env::temp_dir().join("wl-gate-state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    // The whitelist may skip the prompt only inside a real boundary:
    // this fixture simulates a native install, the marker written the
    // way the installer writes it.
    openbutler_daemon::sandbox::InstallShape::NATIVE
        .write(&data)
        .expect("native shape marker");

    // The exception list covers the outside tree this test touches.
    let trusted = vec!["/etc".to_owned()];
    let command_context = |command: &str, trusted: Vec<String>| {
        let mut context = ToolCallContext::new(
            serde_json::json!({ "command": command }),
            ApprovalMode::Workspace,
            workspace.clone(),
            ExecutionHost::Client,
            scratch.clone(),
            data.clone(),
            "ses-wl".to_owned(),
            None,
        )
        .expect("valid context");
        context = context.with_trusted_paths(trusted);
        context
    };

    // The real shell scope hook, the way the catalog wires it.
    let definition = ToolDefinition {
        provider_id: "test",
        name: "execute_command",
        description: String::new(),
        parameters: serde_json::json!({}),
        effect_json: "{}",
        max_result_chars: 4096,
        scope: |ctx| {
            let env = openbutler_daemon::tools::execute_command::ExecuteEnvironment {
                workspace_root: ctx.workspace_root.clone(),
                scratch_root: ctx.scratch_root.clone(),
                command_shell: ctx.command_shell.clone(),
                session_id: Some(ctx.session_id.clone()),
                data_dir: ctx.data_dir.clone(),
                stop: ctx
                    .stop
                    .clone()
                    .or_else(|| Some(Arc::new(AtomicBool::new(false)))),
            };
            let command = ctx
                .input
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let cwd = openbutler_daemon::tools::execute_command::resolve_command_directory(
                ctx.input.get("cwd"),
                &ctx.workspace_root,
            );
            openbutler_daemon::tools::execute_command::command_scope(command, &cwd, &env)
        },
        execute: |_| Box::pin(async { serde_json::json!({ "status": "completed" }) }),
    };

    // Outside + every touched path whitelisted: no prompt.
    let outside = "cat /etc/hosts";
    let decision = assess(&definition, &command_context(outside, trusted.clone()));
    assert!(
        matches!(decision, GateDecision::AutoApproved),
        "a whitelisted outside call skips the prompt: {decision:?}"
    );

    // Outside + a foreign path: still asks (the whitelist never
    // covers what is not on it).
    let decision = assess(&definition, &command_context(outside, Vec::new()));
    assert!(
        matches!(decision, GateDecision::NeedsApproval { .. }),
        "an unlisted outside call still asks: {decision:?}"
    );

    // State: the whitelist never converts a refusal into a run.
    let decision = assess(
        &definition,
        &command_context(
            &format!("cat {}/secret.txt", data.display()),
            vec![data.display().to_string()],
        ),
    );
    assert!(
        matches!(decision, GateDecision::Refused { .. }),
        "state refuses even when whitelisted: {decision:?}"
    );

    // Without a boundary (approval-gated shape, marker removed) the
    // whitelist no longer skips the prompt: an unbounded shell could
    // reach past the listed paths through code the token walk —
    // `outside_candidates` included — cannot see.
    std::fs::remove_file(data.join(openbutler_daemon::sandbox::InstallShape::FILE)).unwrap();
    let decision = assess(&definition, &command_context(outside, trusted));
    assert!(
        matches!(decision, GateDecision::NeedsApproval { .. }),
        "a whitelisted outside call still asks without a boundary: {decision:?}"
    );

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scratch);
    let _ = std::fs::remove_dir_all(&data);
}

/// The whitelist is the outside layer's exception list for every tool,
/// not only the shell: a file tool whose one touched path sits on the
/// list skips the prompt too (found in live testing - a whitelisted
/// `file_read` still asked, because the skip was execute_command-only).
/// A foreign path still asks; state still refuses.
#[test]
fn the_whitelist_skips_the_outside_prompt_for_file_tools_too() {
    use openbutler_daemon::settings::ApprovalMode;
    use openbutler_daemon::tool_runtime::execution::ExecutionHost;
    use openbutler_daemon::tool_runtime::pipeline::{
        GateDecision, ToolCallContext, ToolDefinition, assess,
    };

    let workspace = std::env::temp_dir().join("wl-file-ws");
    let scratch = std::env::temp_dir().join("wl-file-scratch");
    let data = std::env::temp_dir().join("wl-file-state");
    let trusted_dir = std::env::temp_dir().join("wl-file-trusted");
    for dir in [&workspace, &scratch, &data, &trusted_dir] {
        std::fs::create_dir_all(dir).unwrap();
    }
    openbutler_daemon::sandbox::InstallShape::NATIVE
        .write(&data)
        .expect("native shape marker");
    let trusted_file = trusted_dir.join("hello.txt");
    std::fs::write(&trusted_file, "trusted").unwrap();

    let definition = ToolDefinition {
        provider_id: "test",
        name: "file_read",
        description: String::new(),
        parameters: serde_json::json!({}),
        effect_json: "{}",
        max_result_chars: 4096,
        scope: openbutler_daemon::tools::file_text::target_scope,
        execute: |_| Box::pin(async { serde_json::json!({ "status": "ok" }) }),
    };
    let context = |path: &std::path::Path, trusted: Vec<String>| {
        let mut context = ToolCallContext::new(
            serde_json::json!({ "path": path.display().to_string() }),
            ApprovalMode::Workspace,
            workspace.clone(),
            ExecutionHost::Client,
            scratch.clone(),
            data.clone(),
            "ses-wl-file".to_owned(),
            None,
        )
        .expect("valid context");
        context = context.with_trusted_paths(trusted);
        context
    };

    // Outside + whitelisted: no prompt.
    let decision = assess(
        &definition,
        &context(&trusted_file, vec![trusted_dir.display().to_string()]),
    );
    assert!(
        matches!(decision, GateDecision::AutoApproved),
        "a whitelisted file read skips the prompt: {decision:?}"
    );

    // Outside + not whitelisted: still asks.
    let decision = assess(&definition, &context(&trusted_file, Vec::new()));
    assert!(
        matches!(decision, GateDecision::NeedsApproval { .. }),
        "an unlisted outside read still asks: {decision:?}"
    );

    for dir in [&workspace, &scratch, &data, &trusted_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
