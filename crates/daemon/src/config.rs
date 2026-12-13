//! Data directory authority: where OpenButler keeps state.
//!
//! Everything the daemon writes goes through here — nothing is written inside
//! the checkout (a tool that scatters caches next to its source breaks on a
//! read-only install and pollutes the user's git status). The resolution has
//! exactly two rungs: the environment, then the platform convention. No other
//! location on the machine is ever consulted.

use std::path::{Path, PathBuf};

use crate::state::home_dir;

/// Resolves the data directory: `OPENBUTLER_DATA_DIR` when set, otherwise the
/// platform default.
pub fn data_dir() -> PathBuf {
    let dir = std::env::var_os("OPENBUTLER_DATA_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_data_dir);
    absolute_path(dir)
}

pub(crate) fn absolute_path(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    std::env::current_dir()
        .map(|current| current.join(&path))
        .unwrap_or(path)
}

/// The install's machine identity:32 hex characters recorded in
/// `machine.json`, created on first use and stable for the life of the
/// install — the key a workspace record carries as its origin (spec:
/// remote client executor, faz8a task2). A corrupt file is regenerated
/// and the old bytes survive as `machine.json.bak`: the identity is
/// never silently rewritten, and two installs never share an id.
pub fn machine_id(data_dir: &Path) -> String {
    fn read_valid(path: &Path) -> Option<String> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str::<serde_json::Value>(&text)
            .ok()?
            .get("id")?
            .as_str()
            .map(str::to_owned)
            .filter(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    }
    let path = data_dir.join("machine.json");
    if let Some(id) = read_valid(&path) {
        return id;
    }
    let _ = std::fs::create_dir_all(data_dir);
    let ours = uuid::Uuid::new_v4().simple().to_string();
    let payload = serde_json::json!({ "id": ours }).to_string();
    // Claim by exclusive create: exactly one first user writes
    // the identity; everyone else reads the winner's id back.
    // A torn read is a winner mid-write — retry briefly before
    // treating an existing invalid file as corrupt evidence to
    // set aside as .bak and claim again.
    for attempt in 0..50 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                use std::io::Write as _;
                let _ = file.write_all(payload.as_bytes());
                return ours;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Some(id) = read_valid(&path) {
                    return id;
                }
                if attempt == 25 {
                    let _ = std::fs::rename(&path, data_dir.join("machine.json.bak"));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
    read_valid(&path).unwrap_or(ours)
}

/// The stable scratch area (`<tmpdir>/openbutler-daemon`). The dated
/// directory below it changes daily and is disposable; code that must tell
/// a fallback root from a chosen one matches against this prefix.
pub fn scratch_base() -> PathBuf {
    std::env::temp_dir().join("openbutler-daemon")
}

/// The dated scratch root (`getScratchRoot`, legacy `paths.ts` L83):
/// `<tmpdir>/openbutler-daemon/YYYY-MM-DD` — outside the data directory because
/// it is disposable, dated so a day of scratch can be discarded, and
/// reclaimed by the OS at any time (that is the point). The directory name
/// keeps this stack apart from the legacy Node install's scratch.
pub fn scratch_root() -> PathBuf {
    scratch_base().join(chrono::Local::now().format("%Y-%m-%d").to_string())
}

/// A session's own scratch directory (the agent's junk drawer, never a
/// workspace): `<tmpdir>/opb/<account>/<date>/<session-id>` - per
/// account so one account's scraps never enter another's, dated so a
/// day of scratch can be discarded, per session so two sessions never
/// share a file, and outside the data directory because it is
/// disposable (the OS may reclaim it at any time; that is the point).
pub fn session_scratch_root(account_id: &str, session_id: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("opb")
        .join(account_id)
        .join(chrono::Local::now().format("%Y-%m-%d").to_string())
        .join(session_id);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Creates a directory only this account may enter: 0700 on POSIX, so
/// a socket or a log inside it stays out of other users' reach during
/// and after creation; the platform default elsewhere. An existing
/// directory is tightened to the same mode — a host that ran under
/// looser rules upgrades in place, best effort.
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder.recursive(true);
        builder.create(dir)?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn default_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join("AppData").join("Local"));
        base.join("openbutlerd")
    }
    #[cfg(target_os = "macos")]
    {
        home_dir()
            .join("Library")
            .join("Application Support")
            .join("openbutlerd")
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".local").join("share"));
        base.join("openbutlerd")
    }
}

/// The Node program the sidecar runs under, resolved in one order:
///
/// 1. `OPENBUTLER_NODE` — development, and the escape hatch on a machine that
///    already has its own Node,
/// 2. the runtime an install ships beside the binary (`<exe dir>/node/node[.exe]`),
/// 3. `node` on `PATH`.
///
/// The sibling wins over `PATH` on purpose: a packaged host must use the
/// runtime it shipped with, never whatever stray `node` the machine happens to
/// have first.
pub fn node_program() -> PathBuf {
    let exe = std::env::current_exe().ok();
    node_program_in(
        std::env::var_os("OPENBUTLER_NODE"),
        exe.as_deref().and_then(Path::parent),
    )
}

/// [`node_program`] with its inputs given, so the order is testable without
/// touching this process's environment or the filesystem around the test host.
fn node_program_in(override_path: Option<std::ffi::OsString>, exe_dir: Option<&Path>) -> PathBuf {
    if let Some(path) = override_path.filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    if let Some(dir) = exe_dir {
        let name = if cfg!(windows) { "node.exe" } else { "node" };
        let sibling = dir.join("node").join(name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("node")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{absolute_path, node_program_in};
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ob-node-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn runtime_name() -> &'static str {
        if cfg!(windows) { "node.exe" } else { "node" }
    }

    #[test]
    fn a_relative_data_directory_is_resolved_before_a_child_changes_directory() {
        let resolved = absolute_path(PathBuf::from("relative-data"));
        assert!(resolved.is_absolute());
        assert_eq!(
            resolved.file_name(),
            Some(std::ffi::OsStr::new("relative-data"))
        );
    }

    #[test]
    fn the_default_data_directory_is_named_for_the_binary() {
        // The legacy install keeps its registration files under a
        // sibling directory; falling back to that name made a fresh
        // modern install adopt the legacy backend record by accident.
        assert_eq!(
            super::default_data_dir().file_name(),
            Some(std::ffi::OsStr::new("openbutlerd"))
        );
    }

    #[test]
    fn the_environment_wins_over_everything() {
        let dir = scratch("env");
        std::fs::create_dir_all(dir.join("node")).unwrap();
        std::fs::write(dir.join("node").join(runtime_name()), b"").unwrap();

        let resolved = node_program_in(Some(OsString::from("/custom/node")), Some(&dir));
        assert_eq!(resolved, Path::new("/custom/node"));

        let empty = node_program_in(Some(OsString::new()), Some(&dir));
        assert_eq!(
            empty,
            dir.join("node").join(runtime_name()),
            "an empty override is not an override"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_shipped_runtime_beats_the_path() {
        let dir = scratch("ship");
        std::fs::create_dir_all(dir.join("node")).unwrap();
        let shipped = dir.join("node").join(runtime_name());
        std::fs::write(&shipped, b"").unwrap();

        assert_eq!(node_program_in(None, Some(&dir)), shipped);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_shipped_runtime_the_path_name_is_used() {
        let dir = scratch("none");
        assert_eq!(
            node_program_in(None, Some(&dir)),
            PathBuf::from("node"),
            "a source build has no runtime beside it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_private_directory_is_0700_and_tightens_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ob-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // A directory that already exists under loose rules upgrades.
        std::fs::create_dir_all(&dir).expect("a loose directory");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("loose mode");
        super::ensure_private_dir(&dir).expect("private");
        let mode = std::fs::metadata(&dir)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "the data directory is the account's own");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_first_use_agrees_on_one_identity() {
        let dir = std::env::temp_dir().join(format!("ob-machine-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let results: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let dir = dir.clone();
                    scope.spawn(move || super::machine_id(&dir))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("join"))
                .collect()
        });
        assert!(results.iter().all(|id| id == &results[0]), "{results:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
