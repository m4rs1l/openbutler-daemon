//! The deterministic half of auto-review: what can be *proven* safe.
//!
//! Nothing here calls a model. A rule either proves a call read-only — then it
//! runs unattended — or declines to judge it, and the gate asks the owner. The
//! programs below are the ones a shell treats as readers when handed no
//! redirection; anything with a metacharacter is refused outright, because
//! `ls; rm -rf /` is not `ls`.
//!
//! Sources (read 2026-11-27): the source had no policy engine — it sent every
//! call to a model (`auto-review.ts`). This layer sits in front of the ported
//! reviewer: a call proven read-only never reaches the model, and everything
//! else is the reviewer to judge, then the owner.

use serde_json::Value;

/// What the policy engine could establish about one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Judgement {
    /// Proven read-only: no state change, no network, no output redirection.
    Proven,
    /// The engine will not vouch for this call; a human decides.
    Escalate,
}

/// Programs whose only effect is reading. Deliberately short:
/// `git`, `docker`, `npm` and friends hide writes behind subcommands, and an
/// allowlist for those is a policy decision that needs its own review.
/// `find` is out because `-exec`/`-delete` turn it into a writer.
const READ_ONLY_PROGRAMS: [&str; 17] = [
    "ls", "pwd", "cat", "head", "tail", "wc", "grep", "egrep", "fgrep", "which", "whoami", "id",
    "uname", "stat", "file", "dir", "findstr",
];

/// Flags that turn a reader into a writer on the programs above.
const WRITING_FLAGS: [&str; 4] = ["-exec", "-delete", "--in-place", "--output"];

/// Judges one call. A tool this engine does not know is never proven safe.
pub fn judge(tool: &str, input: &Value) -> Judgement {
    match tool {
        "execute_command" => judge_command(input),
        // Read-only file tools cannot change state, and the gate has
        // already proven the path inside the workspace.
        "file_read" | "glob" | "grep" | "session_list" | "session_read" | "session_search" => {
            Judgement::Proven
        }
        // A writer always goes to the reviewer, then the owner.
        "file_write" | "file_edit" => Judgement::Escalate,
        _ => Judgement::Escalate,
    }
}

fn judge_command(input: &Value) -> Judgement {
    let Some(command) = input.get("command").and_then(Value::as_str) else {
        return Judgement::Escalate;
    };
    if command.trim().is_empty() || has_metacharacter(command) {
        return Judgement::Escalate;
    }
    let mut words = command.split_whitespace();
    let Some(program) = words.next() else {
        return Judgement::Escalate;
    };
    // A path (`/bin/ls`, `.\dir.exe`) is not a bare name: a wrapper can be called
    // anything, so only the bare program is trusted.
    if !READ_ONLY_PROGRAMS.contains(&program) {
        return Judgement::Escalate;
    }
    if words.any(is_writing_flag) {
        return Judgement::Escalate;
    }
    Judgement::Proven
}

/// Shell syntax that can chain, redirect, substitute or background: any of these
/// and the command is not a single read-only invocation any more.
fn has_metacharacter(command: &str) -> bool {
    command
        .chars()
        .any(|c| matches!(c, ';' | '|' | '&' | '>' | '<' | '`' | '\n' | '\r'))
        || command.contains("$(")
        || command.contains("${")
}

fn is_writing_flag(word: &str) -> bool {
    let lowered = word.to_ascii_lowercase();
    WRITING_FLAGS.iter().any(|flag| lowered == *flag) || lowered.starts_with("--output=")
}

#[cfg(test)]
mod tests {
    use super::{Judgement, judge};
    use serde_json::json;

    fn call(command: &str) -> Judgement {
        judge("execute_command", &json!({ "command": command }))
    }

    #[test]
    fn a_bare_reader_is_proven_safe() {
        assert_eq!(call("ls"), Judgement::Proven);
        assert_eq!(call("ls -la src"), Judgement::Proven);
        assert_eq!(call("grep -n pattern file.txt"), Judgement::Proven);
        assert_eq!(call("cat Cargo.toml"), Judgement::Proven);
    }

    #[test]
    fn a_writer_is_never_proven_safe() {
        assert_eq!(call("rm -rf build"), Judgement::Escalate);
        assert_eq!(call("git push --force"), Judgement::Escalate);
        assert_eq!(call("npm publish"), Judgement::Escalate);
        assert_eq!(call("./ls"), Judgement::Escalate);
        assert_eq!(call("/bin/ls"), Judgement::Escalate);
    }

    #[test]
    fn a_reader_turned_writer_is_escalated() {
        // Chaining, redirection, substitution, backgrounding.
        assert_eq!(call("ls; rm -rf /"), Judgement::Escalate);
        assert_eq!(call("cat a > b"), Judgement::Escalate);
        assert_eq!(call("ls && rm x"), Judgement::Escalate);
        assert_eq!(call("echo $(rm -rf /)"), Judgement::Escalate);
        assert_eq!(call("ls `rm x`"), Judgement::Escalate);
        assert_eq!(call("ls &"), Judgement::Escalate);
        // A writing flag on a reader.
        assert_eq!(call("find . -delete"), Judgement::Escalate);
        assert_eq!(call("grep --output=x y"), Judgement::Escalate);
    }

    #[test]
    fn an_empty_or_malformed_command_is_escalated() {
        assert_eq!(call(""), Judgement::Escalate);
        assert_eq!(call("   "), Judgement::Escalate);
        assert_eq!(judge("execute_command", &json!({})), Judgement::Escalate);
        assert_eq!(
            judge("execute_command", &json!({ "command": 7 })),
            Judgement::Escalate
        );
    }

    #[test]
    fn a_tool_the_engine_does_not_know_is_never_proven() {
        assert_eq!(
            judge("write_file", &json!({ "path": "x" })),
            Judgement::Escalate
        );
        assert_eq!(
            judge("read_file", &json!({ "path": "x" })),
            Judgement::Escalate
        );
    }
}
