//! Windows: the per-user Run key login entry.

use super::{Entry, EntryKind};

/// The key every per-user login entry lives under.
pub const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
/// The value name this product owns; nothing else may write it.
pub const VALUE: &str = "OpenButler";
/// The executor entry's own value name, beside the host's.
pub const EXECUTOR_VALUE: &str = "OpenButlerExecutor";

/// The Run value name an entry kind owns.
pub fn value_name(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Host => VALUE,
        EntryKind::Executor => EXECUTOR_VALUE,
    }
}

/// The `reg.exe` arguments that write the entry.
pub fn write_arguments(entry: &Entry) -> Vec<String> {
    vec![
        "add".to_owned(),
        RUN_KEY.to_owned(),
        "/v".to_owned(),
        value_name(entry.kind).to_owned(),
        "/t".to_owned(),
        "REG_SZ".to_owned(),
        "/d".to_owned(),
        entry.command_line(),
        "/f".to_owned(),
    ]
}

/// The `reg.exe` arguments that remove it.
pub fn delete_arguments(kind: EntryKind) -> Vec<String> {
    vec![
        "delete".to_owned(),
        RUN_KEY.to_owned(),
        "/v".to_owned(),
        value_name(kind).to_owned(),
        "/f".to_owned(),
    ]
}

/// Writes the entry, but never over one that is not ours: a Run value that
/// already belongs to another command is refused, unchanged.
pub fn install(entry: &Entry) -> Result<(), String> {
    let name = value_name(entry.kind);
    let foreign = read(entry.kind).filter(|existing| !belongs_to(existing, &entry.program));
    if let Some(existing) = foreign {
        return Err(format!(
            "The Run value \"{name}\" already belongs to another command ({existing}); OpenButler left it unchanged."
        ));
    }
    run(&write_arguments(entry))
}

/// The value that is there now, if any.
pub fn read(kind: EntryKind) -> Option<String> {
    let output = std::process::Command::new("reg")
        .args(["query", RUN_KEY, "/v", value_name(kind)])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_query(&String::from_utf8_lossy(&output.stdout), value_name(kind))
}

/// The value line of a `reg query` answer: name, type, data.
pub fn parse_query(stdout: &str, name: &str) -> Option<String> {
    stdout
        .lines()
        .find(|line| line.trim_start().starts_with(name))
        .and_then(|line| line.split("REG_SZ").nth(1))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Whether an existing value already points at this host binary.
pub fn belongs_to(value: &str, program: &std::path::Path) -> bool {
    value.contains(&program.display().to_string())
}

/// Removes the entry, but only one that is ours. Returns whether a value
/// was there, so the caller can say what happened. A foreign value is
/// left alone and counted as present: it is not ours to delete, and
/// the install guard reports it if a write is ever attempted.
pub fn remove(kind: EntryKind, program: &std::path::Path) -> Result<bool, String> {
    match read(kind) {
        None => Ok(false),
        Some(existing) if !belongs_to(&existing, program) => Ok(true),
        Some(_) => match run(&delete_arguments(kind)) {
            // A value that vanished between the read and the delete is
            // already gone: uninstall stays idempotent.
            Err(error) if missing_entry(&error) => Ok(true),
            Err(error) => Err(error),
            Ok(()) => Ok(true),
        },
    }
}

/// Whether reg.exe said the value was not there.
pub fn missing_entry(stderr: &str) -> bool {
    stderr.contains("unable to find")
}

fn run(arguments: &[String]) -> Result<(), String> {
    let output = std::process::Command::new("reg")
        .args(arguments)
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}
