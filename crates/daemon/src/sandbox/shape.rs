//! The install facts: two independent truths this install recorded
//! (product rule, 2026-12-10 — the container and the native layer
//! are different things).
//!
//! - **agent-computer** — does this install carry the agent's own
//!   computer (docker containers, daemon side)? A place and a feature.
//! - **client-protection** — is client-side work wrapped by the
//!   OS-native layer, or does only the approval gate stand? A guard,
//!   never a place.
//!
//! Marker file: `<data_dir>/install-shape` with two lines:
//!
//! ```text
//! agent-computer=docker|none
//! client-protection=native|approval
//! ```
//!
//! A legacy single-word marker (`docker` / `native` / `approval`) is
//! read as the old three-way choice and completed: the protection
//! fact comes from the platform probe, so a legacy `docker` install
//! gains the native layer wherever the platform has one (owner
//! decision, 2026-12-10 — the gap closes for existing installs too).
//! An absent or unreadable marker answers `None`: never a guess.

use std::path::{Path, PathBuf};

/// Whether this install carries the agent's own computer (daemon-side
/// containers). Independent of how client work is protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentComputer {
    /// Docker is present; `host=container` calls may resolve.
    Docker,
    /// No containers: the agent has no computer of its own here.
    None,
}

/// How client-side work is protected. Independent of the agent's
/// computer: a docker install may still carry the native layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientProtection {
    /// The OS-native layer (bwrap / Seatbelt / MXC) wraps client runs.
    Native,
    /// No native layer: only the approval gate stands.
    Approval,
}

/// Both install facts, read from the one marker file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallShape {
    /// The agent's own computer (daemon side).
    pub agent_computer: AgentComputer,
    /// The guard over client-side work.
    pub client_protection: ClientProtection,
}

impl InstallShape {
    /// The marker file's name inside the data directory.
    pub const FILE: &'static str = "install-shape";

    /// The docker install preset: the agent's computer, no client
    /// boundary recorded (deterministic in tests whatever the host
    /// platform probes; a real install completes the protection fact
    /// through [`InstallShape::detect`] or the legacy read).
    pub const DOCKER: Self = Self {
        agent_computer: AgentComputer::Docker,
        client_protection: ClientProtection::Approval,
    };
    /// The plain install with a native layer and no containers.
    pub const NATIVE: Self = Self {
        agent_computer: AgentComputer::None,
        client_protection: ClientProtection::Native,
    };
    /// No boundary backend at all: the approval gate only.
    pub const APPROVAL: Self = Self {
        agent_computer: AgentComputer::None,
        client_protection: ClientProtection::Approval,
    };

    /// Reads the marker; an absent, partial, or unreadable marker
    /// answers `None` (the caller decides how to complete an old
    /// install — never a per-call probe).
    pub fn read(data_dir: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(marker_path(data_dir)).ok()?;
        let text = text.trim();
        if text.contains('=') {
            return Self::parse_two_line(text);
        }
        Self::parse_legacy(text)
    }

    /// The two-line format: both facts must be present and known.
    fn parse_two_line(text: &str) -> Option<Self> {
        let mut computer = None;
        let mut protection = None;
        for line in text.lines() {
            match line.split_once('=') {
                Some(("agent-computer", "docker")) => computer = Some(AgentComputer::Docker),
                Some(("agent-computer", "none")) => computer = Some(AgentComputer::None),
                Some(("client-protection", "native")) => {
                    protection = Some(ClientProtection::Native)
                }
                Some(("client-protection", "approval")) => {
                    protection = Some(ClientProtection::Approval)
                }
                _ => return None,
            }
        }
        Some(Self {
            agent_computer: computer?,
            client_protection: protection?,
        })
    }

    /// The legacy single word: the old three-way choice, with the
    /// protection fact completed from the platform probe — a legacy
    /// `docker` install gains the native layer where the platform
    /// carries one (owner decision, 2026-12-10).
    fn parse_legacy(text: &str) -> Option<Self> {
        let shape = match text {
            "docker" => Self {
                agent_computer: AgentComputer::Docker,
                client_protection: platform_protection(),
            },
            "native" => Self::NATIVE,
            "approval" => Self::APPROVAL,
            _ => return None,
        };
        Some(shape)
    }

    /// Writes the marker (the installer's job; the daemon's one-time
    /// backfill for installs that predate it).
    pub fn write(self, data_dir: &Path) -> std::io::Result<()> {
        let computer = match self.agent_computer {
            AgentComputer::Docker => "docker",
            AgentComputer::None => "none",
        };
        let protection = match self.client_protection {
            ClientProtection::Native => "native",
            ClientProtection::Approval => "approval",
        };
        std::fs::create_dir_all(data_dir)?;
        std::fs::write(
            marker_path(data_dir),
            format!("agent-computer={computer}\nclient-protection={protection}\n"),
        )
    }

    /// One-time completion for installs that predate the marker: when
    /// it is absent, run the same auto choice the installer would make
    /// and record it. An existing marker — either format — is never
    /// rewritten (the install's decision stands), and an unknown
    /// marker is replaced by the auto choice rather than trusted.
    pub fn backfill(data_dir: &Path) -> std::io::Result<()> {
        match Self::read(data_dir) {
            Some(_) => Ok(()),
            None => Self::detect().write(data_dir),
        }
    }

    /// The auto choice, as two independent facts: the engine decides
    /// the agent's computer, the platform probe decides the client
    /// guard — one never excludes the other.
    pub fn detect() -> Self {
        let agent_computer = if engine_answers() {
            AgentComputer::Docker
        } else {
            AgentComputer::None
        };
        Self {
            agent_computer,
            client_protection: platform_protection(),
        }
    }

    /// Whether this install carries the agent's own computer: only
    /// that fact may answer `host=container` calls.
    pub fn has_container(self) -> bool {
        self.agent_computer == AgentComputer::Docker
    }

    /// Whether client-side runs are wrapped by the native layer —
    /// independent of the agent's computer.
    pub fn has_boundary(self) -> bool {
        self.client_protection == ClientProtection::Native
    }
}

/// The platform's own answer for the protection fact: whatever
/// native backend this machine carries, else the approval gate.
fn platform_protection() -> ClientProtection {
    if super::native::NativeSandbox::detect().has_boundary() {
        ClientProtection::Native
    } else {
        ClientProtection::Approval
    }
}

fn marker_path(data_dir: &Path) -> PathBuf {
    data_dir.join(InstallShape::FILE)
}

/// Whether the docker engine answers `docker info` right now (the
/// installer's own probe, ported): a missing binary or a dead daemon
/// reads as "no".
fn engine_answers() -> bool {
    let Ok(output) = std::process::Command::new("docker").arg("info").output() else {
        return false;
    };
    output.status.success()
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
    fn the_marker_round_trips_every_preset() {
        let dir = temp_dir("round");
        for shape in [
            InstallShape::DOCKER,
            InstallShape::NATIVE,
            InstallShape::APPROVAL,
        ] {
            shape.write(&dir).expect("write");
            assert_eq!(InstallShape::read(&dir), Some(shape));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_absent_partial_or_unknown_marker_is_none_never_a_guess() {
        let dir = temp_dir("absent");
        assert_eq!(InstallShape::read(&dir), None, "absent is not a shape");
        std::fs::write(dir.join(InstallShape::FILE), "banana\n").unwrap();
        assert_eq!(InstallShape::read(&dir), None, "garbage is not a shape");
        std::fs::write(
            dir.join(InstallShape::FILE),
            "agent-computer=docker\nclient-protection=banana\n",
        )
        .unwrap();
        assert_eq!(InstallShape::read(&dir), None, "half a shape is none");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backfill_completes_a_missing_marker_once_and_never_rewrites() {
        let dir = temp_dir("backfill");
        // Absent: the auto choice is recorded exactly once.
        InstallShape::backfill(&dir).expect("backfill");
        assert!(InstallShape::read(&dir).is_some(), "a shape lands");
        // Present: the install's decision stands, even a forced one.
        InstallShape::DOCKER.write(&dir).unwrap();
        InstallShape::backfill(&dir).expect("backfill over present");
        assert_eq!(
            InstallShape::read(&dir),
            Some(InstallShape::DOCKER),
            "backfill never rewrites a marker"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_two_facts_are_independent() {
        // The product rule (2026-12-10): a docker install may carry
        // the native layer — the old enum could not say this.
        let dir = temp_dir("independent");
        InstallShape {
            agent_computer: AgentComputer::Docker,
            client_protection: ClientProtection::Native,
        }
        .write(&dir)
        .unwrap();
        let shape = InstallShape::read(&dir).expect("reads back");
        assert!(shape.has_container(), "the agent's computer stands");
        assert!(shape.has_boundary(), "the client guard stands too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_legacy_docker_marker_gains_the_platform_protection() {
        // Owner decision (2026-12-10): the legacy three-way word is
        // completed with the platform probe, so an existing docker
        // install closes the gap wherever the platform has a layer.
        let dir = temp_dir("legacy");
        std::fs::write(dir.join(InstallShape::FILE), "docker").unwrap();
        let shape = InstallShape::read(&dir).expect("legacy reads");
        assert_eq!(shape.agent_computer, AgentComputer::Docker);
        let expected = if crate::sandbox::native::NativeSandbox::detect().has_boundary() {
            ClientProtection::Native
        } else {
            ClientProtection::Approval
        };
        assert_eq!(shape.client_protection, expected, "platform completes it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_docker_fact_carries_a_container() {
        assert!(InstallShape::DOCKER.has_container());
        assert!(!InstallShape::NATIVE.has_container());
        assert!(!InstallShape::APPROVAL.has_container());
        assert!(InstallShape::NATIVE.has_boundary());
        assert!(!InstallShape::DOCKER.has_boundary());
        assert!(!InstallShape::APPROVAL.has_boundary());
    }
}
