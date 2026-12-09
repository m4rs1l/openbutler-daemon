//! The install shape: which boundary backend this install chose, read
//! from the marker the installer writes (spec: "the install chooses the
//! backend"). Every runtime decision reads this one file — there is no
//! per-call probing and no fallback: the shape is a install-time fact.
//!
//! Marker file: `<data_dir>/install-shape` containing one of
//! `docker`, `native`, `approval`.

use std::fmt;
use std::path::{Path, PathBuf};

/// Which boundary this install runs with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallShape {
    /// Docker is present and this install uses containers for the
    /// account sandboxes.
    Docker,
    /// The OS-native sandbox (bwrap / Seatbelt / MXC).
    Native,
    /// No boundary backend: the approval gate is the only layer.
    Approval,
}

impl InstallShape {
    /// The marker file's name inside the data directory.
    pub const FILE: &'static str = "install-shape";

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Native => "native",
            Self::Approval => "approval",
        }
    }

    /// Reads the marker; an absent or unreadable marker answers
    /// `None` (the caller decides how to complete an old install —
    /// never a per-call probe).
    pub fn read(data_dir: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(marker_path(data_dir)).ok()?;
        match text.trim() {
            "docker" => Some(Self::Docker),
            "native" => Some(Self::Native),
            "approval" => Some(Self::Approval),
            _ => None,
        }
    }

    /// Writes the marker (the installer's job; the daemon's one-time
    /// backfill for installs that predate it).
    pub fn write(self, data_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        std::fs::write(marker_path(data_dir), self.as_str())
    }

    /// Whether this shape carries a real container boundary: only the
    /// docker shape may answer `host=container` calls.
    pub fn has_container(self) -> bool {
        self == Self::Docker
    }
}

impl fmt::Display for InstallShape {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

fn marker_path(data_dir: &Path) -> PathBuf {
    data_dir.join(InstallShape::FILE)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ob-shape-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_marker_round_trips_every_shape() {
        let dir = temp_dir("round");
        for shape in [
            InstallShape::Docker,
            InstallShape::Native,
            InstallShape::Approval,
        ] {
            shape.write(&dir).expect("write");
            assert_eq!(InstallShape::read(&dir), Some(shape));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_absent_or_unknown_marker_is_none_never_a_guess() {
        let dir = temp_dir("absent");
        assert_eq!(InstallShape::read(&dir), None, "absent is not a shape");
        std::fs::write(dir.join(InstallShape::FILE), "banana\n").unwrap();
        assert_eq!(InstallShape::read(&dir), None, "garbage is not a shape");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_docker_shape_carries_a_container() {
        assert!(InstallShape::Docker.has_container());
        assert!(!InstallShape::Native.has_container());
        assert!(!InstallShape::Approval.has_container());
    }
}
