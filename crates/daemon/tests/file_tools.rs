//! The file tools: read, write, edit, glob and grep. Every pin here fails
//! without the behaviour it names: paging and hashing, the write gate, the
//! three edit modes, the scan rules, and the approval gate each tool
//! answers with.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use openbutler_daemon::settings::ApprovalMode;
use openbutler_daemon::tool_runtime::execution::ExecutionHost;
use openbutler_daemon::tool_runtime::pipeline::{
    GateDecision, GateReason, ToolCallContext, ToolDefinition, assess,
};
use openbutler_daemon::tool_runtime::workspace_scope::WorkspaceScope;
use openbutler_daemon::tools::file_edit::create_file_edit_tool;
use openbutler_daemon::tools::file_read::{MAX_READ_RESULT_CHARS, create_file_read_tool};
use openbutler_daemon::tools::file_search::{create_glob_tool, create_grep_tool};
use openbutler_daemon::tools::file_write::create_file_write_tool;
use serde_json::{Value, json};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    root: PathBuf,
    data: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let unique = NEXT.fetch_add(1, Ordering::SeqCst);
        let base =
            std::env::temp_dir().join(format!("ob-file-{name}-{}-{unique}", std::process::id()));
        let root = base.join("workspace");
        let data = base.join("data");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        Self { root, data }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.path(relative)).unwrap()
    }

    fn context(&self, input: Value) -> ToolCallContext {
        ToolCallContext::new(
            input,
            ApprovalMode::FullAccess,
            self.root.clone(),
            ExecutionHost::Client,
            self.data.clone(),
            self.data.clone(),
            "ses-AAAAAAAAA".to_owned(),
            None,
        )
        .unwrap()
    }

    fn context_with(&self, input: Value, mode: ApprovalMode) -> ToolCallContext {
        let mut context = self.context(input);
        context.approval_mode = mode;
        context
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(base) = self.root.parent() {
            let _ = std::fs::remove_dir_all(base);
        }
    }
}

async fn run(definition: &ToolDefinition, context: &ToolCallContext) -> Value {
    (definition.execute)(context).await
}

#[tokio::test]
async fn file_read_pages_lines_and_hashes_the_whole_file() {
    let fixture = Fixture::new("read-pages");
    // sha256("abc") is a published constant: the hash must cover the whole
    // file, not the page the caller asked for.
    fixture.write("abc.txt", "abc");
    let tool = create_file_read_tool(&fixture.root);
    let result = run(&tool, &fixture.context(json!({ "path": "abc.txt" }))).await;
    assert_eq!(result["status"], "completed");
    assert_eq!(result["content"], "abc");
    assert_eq!(
        result["sha256"],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    fixture.write("notes.txt", "one\ntwo\nthree\nfour\nfive\n");
    let page = run(
        &tool,
        &fixture.context(json!({ "path": "notes.txt", "offset": 2, "limit": 2 })),
    )
    .await;
    assert_eq!(page["status"], "completed");
    assert_eq!(page["content"], "two\nthree");
    assert_eq!(page["endLine"], 3);
    assert_eq!(page["nextOffset"], 4);
    assert_eq!(page["truncated"], true);
    // The hash is the file's, not the page's.
    let whole = run(&tool, &fixture.context(json!({ "path": "notes.txt" }))).await;
    assert_eq!(page["sha256"], whole["sha256"]);
    assert_eq!(whole["endLine"], 6);
}

#[tokio::test]
async fn file_read_lists_a_directory_with_sizes_and_child_totals() {
    let fixture = Fixture::new("read-dir");
    fixture.write("dir/a.txt", "aaa");
    fixture.write("dir/sub/b.txt", "bb");
    std::fs::create_dir_all(fixture.path("dir/empty")).unwrap();
    let tool = create_file_read_tool(&fixture.root);
    let result = run(&tool, &fixture.context(json!({ "path": "dir" }))).await;
    assert_eq!(result["status"], "completed");
    assert_eq!(result["totalEntries"], 3);
    let entries = result["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["name"], "a.txt");
    assert_eq!(entries[0]["type"], "file");
    assert_eq!(entries[0]["sizeBytes"], 3);
    assert_eq!(entries[1]["name"], "empty");
    assert_eq!(entries[1]["type"], "directory");
    assert_eq!(entries[1]["filesBytes"], 0);
    assert_eq!(entries[2]["name"], "sub");
    assert_eq!(entries[2]["type"], "directory");
    assert_eq!(entries[2]["filesBytes"], 2);
    assert_eq!(entries[2]["childEntries"], 1);
}

#[tokio::test]
async fn file_read_pattern_mode_reports_neighbourhoods() {
    let fixture = Fixture::new("read-pattern");
    fixture.write("log.txt", "alpha\nbeta\nGamma\ndelta\n");
    let tool = create_file_read_tool(&fixture.root);
    let literal = run(
        &tool,
        &fixture.context(json!({ "path": "log.txt", "pattern": "beta", "context": 1 })),
    )
    .await;
    assert_eq!(literal["status"], "completed");
    assert_eq!(literal["matchCount"], 1);
    assert_eq!(literal["content"], "1→alpha\n2→beta\n3→Gamma");

    let folded = run(
        &tool,
        &fixture.context(json!({ "path": "log.txt", "pattern": "BETA", "ignoreCase": true })),
    )
    .await;
    assert_eq!(folded["matchCount"], 1);
    assert_eq!(folded["matches"][0]["line"], 2);

    let missing = run(
        &tool,
        &fixture.context(json!({ "path": "log.txt", "pattern": "zzz" })),
    )
    .await;
    assert_eq!(missing["status"], "no_matches");
    assert_eq!(missing["matchCount"], 0);
}

#[tokio::test]
async fn file_read_refuses_binary_content_with_the_source_sentence() {
    let fixture = Fixture::new("read-binary");
    std::fs::write(fixture.path("blob.bin"), [0x68, 0x00, 0x69]).unwrap();
    let tool = create_file_read_tool(&fixture.root);
    let result = run(&tool, &fixture.context(json!({ "path": "blob.bin" }))).await;
    assert_eq!(result["status"], "unsupported");
    assert_eq!(
        result["error"],
        "Binary or control-character files are not supported."
    );
}

#[tokio::test]
async fn file_write_creates_replaces_and_reports_the_diff() {
    let fixture = Fixture::new("write");
    let tool = create_file_write_tool(&fixture.root);
    let created = run(
        &tool,
        &fixture.context(json!({ "path": "out/hello.txt", "content": "a\nb\n" })),
    )
    .await;
    assert_eq!(created["status"], "completed");
    assert_eq!(created["created"], true);
    assert_eq!(created["lineCount"], 3);
    assert_eq!(created["addedLines"], 3);
    assert_eq!(created["removedLines"], 0);
    assert_eq!(fixture.read("out/hello.txt"), "a\nb\n");

    let replaced = run(
        &tool,
        &fixture.context(json!({ "path": "out/hello.txt", "content": "a\nc\n" })),
    )
    .await;
    assert_eq!(replaced["status"], "completed");
    assert_eq!(replaced["created"], false);
    assert_eq!(replaced["oldLineCount"], 3);
    assert_eq!(replaced["addedLines"], 1);
    assert_eq!(replaced["removedLines"], 1);
    assert_eq!(fixture.read("out/hello.txt"), "a\nc\n");
}

#[tokio::test]
async fn file_write_refuses_control_characters_and_writes_nothing() {
    let fixture = Fixture::new("write-control");
    let tool = create_file_write_tool(&fixture.root);
    let result = run(
        &tool,
        &fixture.context(json!({ "path": "bad.txt", "content": "a\u{0}b" })),
    )
    .await;
    assert_eq!(result["status"], "invalid");
    assert_eq!(
        result["error"],
        "content must not contain binary control characters."
    );
    assert!(!fixture.path("bad.txt").exists());
}

#[tokio::test]
async fn file_edit_replaces_one_exact_occurrence() {
    let fixture = Fixture::new("edit-single");
    fixture.write("edit.txt", "x = 1\ny = 2\nx = 1\n");
    let tool = create_file_edit_tool(&fixture.root);
    let result = run(
        &tool,
        &fixture.context(json!({ "path": "edit.txt", "old": "x = 1", "new": "x = 3" })),
    )
    .await;
    assert_eq!(result["status"], "completed");
    assert_eq!(result["mode"], "replace");
    assert_eq!(result["occurrence"], 1);
    assert_eq!(result["occurrences"], 2);
    assert_eq!(result["line"], 1);
    assert_eq!(fixture.read("edit.txt"), "x = 3\ny = 2\nx = 1\n");
}

#[tokio::test]
async fn file_edit_refuses_an_ambiguous_multi_edit_and_writes_nothing() {
    let fixture = Fixture::new("edit-ambiguous");
    fixture.write("edit.txt", "x = 1\ny = 2\nx = 1\n");
    let tool = create_file_edit_tool(&fixture.root);
    let result = run(
        &tool,
        &fixture.context(json!({
            "path": "edit.txt",
            "edits": [{ "old": "x = 1", "new": "x = 3" }],
        })),
    )
    .await;
    assert_eq!(result["status"], "ambiguous");
    assert_eq!(result["edit"], 1);
    assert_eq!(result["occurrences"], 2);
    assert_eq!(fixture.read("edit.txt"), "x = 1\ny = 2\nx = 1\n");

    let named = run(
        &tool,
        &fixture.context(json!({
            "path": "edit.txt",
            "edits": [{ "old": "x = 1", "new": "x = 3", "occurrence": 2 }],
        })),
    )
    .await;
    assert_eq!(named["status"], "completed");
    assert_eq!(named["applied"], 1);
    assert_eq!(fixture.read("edit.txt"), "x = 1\ny = 2\nx = 3\n");
}

#[tokio::test]
async fn file_edit_range_needs_the_anchor_and_keeps_the_file_untouched() {
    let fixture = Fixture::new("edit-range");
    fixture.write("range.txt", "one\ntwo\nthree\n");
    let tool = create_file_edit_tool(&fixture.root);
    let stale = run(
        &tool,
        &fixture.context(json!({
            "path": "range.txt",
            "startLine": 2,
            "newText": "TWO",
            "anchor": "wrong",
        })),
    )
    .await;
    assert_eq!(stale["status"], "stale_range");
    assert_eq!(stale["actual"], "two");
    assert_eq!(fixture.read("range.txt"), "one\ntwo\nthree\n");

    let applied = run(
        &tool,
        &fixture.context(json!({
            "path": "range.txt",
            "startLine": 2,
            "newText": "TWO",
            "anchor": "two",
        })),
    )
    .await;
    assert_eq!(applied["status"], "completed");
    assert_eq!(applied["mode"], "range");
    assert_eq!(applied["linesReplaced"], 1);
    assert_eq!(fixture.read("range.txt"), "one\nTWO\nthree\n");
}

#[tokio::test]
async fn file_edit_refuses_an_edit_that_breaks_the_bracket_balance() {
    let fixture = Fixture::new("edit-integrity");
    fixture.write("code.rs", "fn main() {\n    let x = 1;\n}\n");
    let tool = create_file_edit_tool(&fixture.root);
    let result = run(
        &tool,
        &fixture.context(json!({ "path": "code.rs", "old": "}", "new": "" })),
    )
    .await;
    assert_eq!(result["status"], "integrity");
    assert_eq!(
        result["error"],
        "The edit would damage the file; nothing was written."
    );
    assert_eq!(fixture.read("code.rs"), "fn main() {\n    let x = 1;\n}\n");
}

#[tokio::test]
async fn glob_matches_at_any_depth_and_skips_noise_directories() {
    let fixture = Fixture::new("glob");
    fixture.write("src/a.ts", "");
    fixture.write("src/deep/b.ts", "");
    fixture.write("src/c.py", "");
    fixture.write("node_modules/x/y.ts", "");
    fixture.write(".git/z.ts", "");
    let tool = create_glob_tool(&fixture.root);
    let any_depth = run(&tool, &fixture.context(json!({ "pattern": "*.ts" }))).await;
    assert_eq!(any_depth["status"], "completed");
    assert_eq!(any_depth["count"], 2);
    assert_eq!(any_depth["truncated"], false);
    let files: Vec<String> = any_depth["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().replace('\\', "/"))
        .collect();
    assert!(files[0].ends_with("src/a.ts"));
    assert!(files[1].ends_with("src/deep/b.ts"));

    let scoped = run(&tool, &fixture.context(json!({ "pattern": "src/**/*.ts" }))).await;
    assert_eq!(scoped["count"], 2);
}

#[tokio::test]
async fn grep_reports_file_line_and_text_and_skips_binary_files() {
    let fixture = Fixture::new("grep");
    fixture.write("a.txt", "hello\nworld\n");
    fixture.write("b.txt", "HELLO\n");
    std::fs::write(fixture.path("bin.dat"), [0x68, 0x00, 0x69]).unwrap();
    let tool = create_grep_tool(&fixture.root);
    let literal = run(
        &tool,
        &fixture.context(json!({ "pattern": "hello", "regex": false })),
    )
    .await;
    assert_eq!(literal["status"], "completed");
    assert_eq!(literal["matchCount"], 1);
    let matches = literal["matches"].as_array().unwrap();
    assert_eq!(matches[0]["line"], 1);
    assert_eq!(matches[0]["text"], "hello");
    assert!(matches[0]["path"].as_str().unwrap().ends_with("a.txt"));
    assert_eq!(literal["filesSearched"], 2);

    let folded = run(&tool, &fixture.context(json!({ "pattern": "(?i)hello" }))).await;
    assert_eq!(folded["matchCount"], 2);
}

#[tokio::test]
async fn the_scope_gate_asks_for_a_path_outside_the_workspace() {
    let fixture = Fixture::new("scope");
    fixture.write("inside.txt", "x");
    let tool = create_file_read_tool(&fixture.root);
    let outside = fixture.root.parent().unwrap().join("outside.txt");
    assert_eq!(
        (tool.scope)(&fixture.context(json!({ "path": outside }))),
        WorkspaceScope::Outside
    );
    assert_eq!(
        (tool.scope)(&fixture.context(json!({ "path": "inside.txt" }))),
        WorkspaceScope::Workspace
    );
    // Workspace mode asks for the outside read; auto-review proves the same
    // call read-only inside the workspace and never widens the door.
    assert_eq!(
        assess(
            &tool,
            &fixture.context_with(json!({ "path": outside }), ApprovalMode::Workspace)
        ),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::OutsideWorkspace
        }
    );
    assert_eq!(
        assess(
            &tool,
            &fixture.context_with(json!({ "path": "inside.txt" }), ApprovalMode::AutoReview)
        ),
        GateDecision::AutoApproved
    );
    let writer = create_file_write_tool(&fixture.root);
    assert_eq!(
        assess(
            &writer,
            &fixture.context_with(
                json!({ "path": "inside.txt", "content": "y" }),
                ApprovalMode::AutoReview
            )
        ),
        GateDecision::NeedsApproval {
            gate_reason: GateReason::ManualReview
        }
    );
}

#[test]
fn the_model_facing_catalog_carries_every_tool() {
    use openbutler_daemon::tool_runtime::catalog::{native_definition, sidecar_tool};

    let root = PathBuf::from(".");
    for name in [
        "execute_command",
        "question",
        "file_read",
        "file_write",
        "file_edit",
        "glob",
        "grep",
        "session_list",
        "session_read",
        "session_search",
    ] {
        let definition = native_definition(name, &root, None)
            .unwrap_or_else(|| panic!("{name} is not in the catalog"));
        let tool = sidecar_tool(&definition).unwrap();
        assert_eq!(tool.name, name);
        assert!(
            tool.parameters["properties"]
                .get("_timeoutSeconds")
                .is_some(),
            "{name} must carry the host timeout field"
        );
        assert!(
            tool.description
                .as_deref()
                .unwrap_or_default()
                .contains(&format!("Source: host/{name}")),
            "{name} must carry its denotation suffix"
        );
    }
}

#[tokio::test]
async fn file_read_raises_the_inline_budget_above_the_pipeline_default() {
    let fixture = Fixture::new("budget");
    let tool = create_file_read_tool(&fixture.root);
    assert_eq!(tool.max_result_chars, MAX_READ_RESULT_CHARS);
    assert_eq!(MAX_READ_RESULT_CHARS, 64_000);
    // A page larger than the pipeline default comes back whole: the tool
    // pages its own output and must not have a requested page shortened.
    let line = "x".repeat(40);
    let content: String = (0..600).map(|_| format!("{line}\n")).collect();
    fixture.write("big.txt", &content);
    let result = run(&tool, &fixture.context(json!({ "path": "big.txt" }))).await;
    assert_eq!(result["status"], "completed");
    assert!(result["content"].as_str().unwrap().len() > 16_000);
    assert_eq!(result["truncated"], false);
}

#[tokio::test]
async fn reading_a_state_file_is_refused() {
    let fixture = Fixture::new("read-state");
    let state = fixture.data.join("openbutler.db");
    std::fs::write(&state, b"not really a database").unwrap();
    let tool = create_file_read_tool(&fixture.root);

    // The resolve-time check does not care about the approval mode:
    // this context is full-access, and the state set is still closed
    // (enforcement point 3).
    let direct = state.display().to_string();
    let result = run(&tool, &fixture.context(json!({ "path": direct }))).await;
    assert_eq!(result["status"], "error", "{result}");
    assert_eq!(
        result["error"],
        openbutler_daemon::self_protected::REFUSAL,
        "{result}"
    );

    // The walk-out-then-in shape resolves into the set too.
    let result = run(
        &tool,
        &fixture.context(json!({ "path": "../data/openbutler.db" })),
    )
    .await;
    assert_eq!(result["status"], "error", "{result}");
    assert_eq!(
        result["error"],
        openbutler_daemon::self_protected::REFUSAL,
        "{result}"
    );

    // A workspace file still reads.
    fixture.write("notes.txt", "hello");
    let ok = run(&tool, &fixture.context(json!({ "path": "notes.txt" }))).await;
    assert_eq!(ok["status"], "completed", "{ok}");

    // A write refuses before anything lands in the state set.
    let write = create_file_write_tool(&fixture.root);
    let target = fixture.data.join("secrets.txt");
    let result = run(
        &write,
        &fixture.context(json!({ "path": target.display().to_string(), "content": "x" })),
    )
    .await;
    assert_eq!(result["status"], "error", "{result}");
    assert_eq!(
        result["error"],
        openbutler_daemon::self_protected::REFUSAL,
        "{result}"
    );
    assert!(!target.exists(), "nothing lands in the state set");
}

#[tokio::test]
async fn grep_never_reads_state_through_an_ancestor_root() {
    let fixture = Fixture::new("grep-state");
    fixture.write("notes.txt", "needlevisible\n");
    std::fs::write(fixture.data.join("settings.yaml"), "needlesecret: true\n").unwrap();
    let tool = create_grep_tool(&fixture.root);
    // The ancestor root contains the state directory; the walk must
    // prune it instead of reading state lines (review High).
    let ancestor = fixture.root.parent().unwrap().display().to_string();
    let result = run(
        &tool,
        &fixture.context(json!({ "pattern": "needle", "regex": false, "path": ancestor })),
    )
    .await;
    assert_eq!(result["status"], "completed", "{result}");
    let matches = result["matches"].as_array().expect("matches");
    for entry in matches {
        let path = entry["path"].as_str().expect("path");
        assert!(
            !path.contains("settings.yaml"),
            "state is never read through a parent root: {path}"
        );
    }
    assert!(
        matches
            .iter()
            .any(|entry| entry["path"].as_str().expect("path").ends_with("notes.txt")),
        "legitimate files under the ancestor are still found: {matches:?}"
    );
}

#[tokio::test]
async fn glob_never_lists_state_through_an_ancestor_root() {
    let fixture = Fixture::new("glob-state");
    fixture.write("notes.txt", "x");
    std::fs::write(fixture.data.join("secrets.env"), "KEY=1").unwrap();
    let tool = create_glob_tool(&fixture.root);
    let ancestor = fixture.root.parent().unwrap().display().to_string();
    let result = run(
        &tool,
        &fixture.context(json!({ "pattern": "**/*", "path": ancestor })),
    )
    .await;
    assert_eq!(result["status"], "completed", "{result}");
    let files = result["files"].as_array().expect("files");
    for entry in files {
        let path = entry.as_str().expect("path");
        assert!(
            !path.contains("secrets.env"),
            "state never appears in a glob: {path}"
        );
    }
    assert!(
        files
            .iter()
            .any(|entry| entry.as_str().expect("path").ends_with("notes.txt")),
        "legitimate files under the ancestor are still listed: {files:?}"
    );
}

/// Regression (security hunt): a hardlink inside the workspace
/// pointing at a state file reads as that state file — name-based
/// classification canonicalizes the hardlink to itself and calls
/// it Workspace (auto-approved). The execution-time identity
/// check refuses it, for reads and for grep alike.
#[tokio::test]
async fn a_hardlink_into_state_is_refused_by_identity_not_by_name() {
    let fixture = Fixture::new("hardlink-state");
    std::fs::write(fixture.data.join("keys.json"), "STATESECRET\n").unwrap();
    std::fs::hard_link(fixture.data.join("keys.json"), fixture.path("innocent.txt")).unwrap();

    let read_tool = create_file_read_tool(&fixture.root);
    let context = fixture.context_with(json!({ "path": "innocent.txt" }), ApprovalMode::Workspace);
    let decision = assess(&read_tool, &context);
    assert_eq!(
        decision,
        GateDecision::AutoApproved,
        "the name-based gate cannot see the link (documented residual)"
    );
    let result = run(&read_tool, &context).await;
    assert_eq!(
        result["error"],
        openbutler_daemon::self_protected::REFUSAL,
        "execution refuses by file identity: {result}"
    );

    let grep_tool = create_grep_tool(&fixture.root);
    fixture.write("notes.txt", "ordinary line\n");
    let result = run(
        &grep_tool,
        &fixture.context_with(
            json!({ "pattern": "STATESECRET", "path": "." }),
            ApprovalMode::Workspace,
        ),
    )
    .await;
    assert_eq!(result["status"], "completed", "{result}");
    let matches = result["matches"].as_array().expect("matches");
    assert!(
        matches.is_empty(),
        "grep never surfaces the linked state content: {matches:?}"
    );
}
