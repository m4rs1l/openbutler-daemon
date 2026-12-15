//! Per-account sandbox network state: the egress mode of the
//! account's agent computer and the domain allowlist the
//! restricted mode enforces through its 3proxy container.
//!
//! Stored beside the account's MCP definitions: the mode in
//! `accounts/<account>/sandbox.yaml`, the domain list in
//! `accounts/<account>/allowlist.txt` (one domain per line,
//! seeded from the embedded default on first load so the owner
//! can edit it directly). Both ride the same transactional
//! atomic writes. A missing sandbox file is the default state:
//! network off, the seeded allowlist. The seed is deliberately broad — OS
//! update mirrors, language package registries, container
//! registries, VCS hosts, AI/provider APIs and the everyday
//! reference sites — because "restricted" must still let an agent
//! do ordinary development work; anything else an account needs
//! it adds itself.

#[cfg(test)]
use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

/// The sandbox egress modes: nothing, allowlisted, everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxNetworkMode {
    Off,
    Restricted,
    Open,
}

impl SandboxNetworkMode {
    /// Parses the stored (and wire) spelling.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "off" => Some(Self::Off),
            "restricted" => Some(Self::Restricted),
            "open" => Some(Self::Open),
            _ => None,
        }
    }

    /// The stored (and wire) spelling.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Restricted => "restricted",
            Self::Open => "open",
        }
    }
}

/// One account's sandbox network state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxState {
    pub network: SandboxNetworkMode,
    pub allowlist: Vec<String>,
}

impl Default for SandboxState {
    fn default() -> Self {
        // Restricted by default: an agent that cannot reach apt,
        // npm or PyPI in its sandbox is a sandbox that cannot work,
        // and the allowlist bounds what restricted can reach.
        Self {
            network: SandboxNetworkMode::Restricted,
            allowlist: default_allowlist(),
        }
    }
}

/// The account's sandbox file, beside its MCP definitions.
fn account_file(data_dir: &Path, account_id: &str) -> std::path::PathBuf {
    data_dir
        .join("accounts")
        .join(account_id)
        .join("sandbox.yaml")
}

/// The account's own allowlist file: the editable copy of the
/// seeded list, materialized at first load.
fn allowlist_file(data_dir: &Path, account_id: &str) -> std::path::PathBuf {
    data_dir
        .join("accounts")
        .join(account_id)
        .join("allowlist.txt")
}

/// The header every written allowlist file carries.
const ALLOWLIST_HEADER: &str = "# This account's sandbox egress allowlist (restricted mode).\n# One domain per line; a `*.` prefix matches subdomains only.\n# Edited by `openbutler sandbox allowlist` or directly here; the\n# daemon reloads it whenever the sandbox state is applied.\n";

/// Writes the allowlist file atomically (staging + rename). The
/// caller holds the transaction lock.
fn write_allowlist_file(
    data_dir: &Path,
    account_id: &str,
    allowlist: &[String],
) -> Result<(), String> {
    let dir = data_dir.join("accounts").join(account_id);
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let mut text = String::from(ALLOWLIST_HEADER);
    for domain in allowlist {
        text.push_str(domain);
        text.push('\n');
    }
    let staging = dir.join("allowlist.txt.tmp");
    std::fs::write(&staging, text).map_err(|error| error.to_string())?;
    std::fs::rename(&staging, allowlist_file(data_dir, account_id))
        .map_err(|error| error.to_string())
}

/// Reads the account allowlist file. Absent file: the seed is
/// materialized (written) and returned — the account's copy is
/// born at first load, never silently divergent from the seed.
/// Present file is the truth, parsed line by line: blanks and
/// `#` comments skip, invalid lines skip loudly, duplicates
/// collapse to their first occurrence.
fn load_allowlist_unlocked(
    data_dir: &Path,
    account_id: &str,
    logger: &crate::logging::Logger,
) -> Result<Vec<String>, String> {
    let path = allowlist_file(data_dir, account_id);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let seed = default_allowlist();
            write_allowlist_file(data_dir, account_id, &seed)?;
            return Ok(seed);
        }
        Err(error) => return Err(error.to_string()),
    };
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match normalize_domain(line) {
            Some(domain) => {
                if !out.contains(&domain) {
                    out.push(domain);
                }
            }
            None => {
                logger.warn(
                    "settings.allowlist_skipped",
                    serde_json::json!({"path": path.display().to_string(), "line": line})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
            }
        }
    }
    Ok(out)
}

fn parse_yaml(text: &str) -> Result<Value, String> {
    serde_saphyr::from_str_with_options(text, serde_saphyr::options! { strict_booleans: true })
        .map_err(|error| error.to_string())
}

/// Parses one stored allowlist entry: an optional `*.` prefix over a
/// plain multi-label domain. Returns the normalized entry.
pub fn normalize_domain(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    let bare = trimmed.strip_prefix("*.").unwrap_or(&trimmed);
    if bare.is_empty() || bare.len() > 253 {
        return None;
    }
    if bare.split('.').any(|label| {
        label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
    }) {
        return None;
    }
    Some(trimmed)
}

fn load_unlocked(
    data_dir: &Path,
    account_id: &str,
    logger: &crate::logging::Logger,
) -> Result<SandboxState, String> {
    let path = account_file(data_dir, account_id);
    let network = {
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.to_string()),
        };
        if text.as_deref().is_none_or(|text| text.trim().is_empty()) {
            SandboxNetworkMode::Restricted
        } else {
            let parsed = parse_yaml(text.as_deref().unwrap_or_default())?;
            if parsed.is_null() {
                SandboxNetworkMode::Restricted
            } else {
                let Some(record) = parsed.as_object() else {
                    return Err(format!("{} must be a mapping", path.display()));
                };
                for key in record.keys() {
                    if key != "network" {
                        return Err(format!(
                            "{}: \"{key}\" is not a sandbox setting",
                            path.display()
                        ));
                    }
                }
                match record.get("network") {
                    None | Some(Value::Null) => SandboxNetworkMode::Restricted,
                    Some(Value::String(text)) => {
                        SandboxNetworkMode::parse(text).ok_or_else(|| {
                            format!(
                                "{}: network must be off, restricted, or open",
                                path.display()
                            )
                        })?
                    }
                    Some(_) => {
                        return Err(format!(
                            "{}: network must be off, restricted, or open",
                            path.display()
                        ));
                    }
                }
            }
        }
    };
    let allowlist = load_allowlist_unlocked(data_dir, account_id, logger)?;
    Ok(SandboxState { network, allowlist })
}

/// The account's sandbox state, read under the settings transaction
/// lock. A missing file is the default state (off + seeded list).
pub fn load_account_sandbox(
    data_dir: &Path,
    account_id: &str,
    logger: &crate::logging::Logger,
) -> Result<SandboxState, String> {
    let _lock = super::transaction::acquire(data_dir, super::transaction::default_wait())
        .map_err(|error| error.to_string())?;
    load_unlocked(data_dir, account_id, logger)
}

fn save_unlocked(data_dir: &Path, account_id: &str, state: &SandboxState) -> Result<(), String> {
    let dir = data_dir.join("accounts").join(account_id);
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let value = serde_json::json!({
        "network": state.network.as_str(),
    });
    let text = serde_saphyr::to_string_with_options(
        &value,
        serde_saphyr::ser_options! {
            indent_step: 2,
            folded_wrap_chars: 120,
        },
    )
    .map_err(|error| error.to_string())?;
    let staging = dir.join("sandbox.yaml.tmp");
    std::fs::write(&staging, text).map_err(|error| error.to_string())?;
    std::fs::rename(&staging, account_file(data_dir, account_id))
        .map_err(|error| error.to_string())?;
    write_allowlist_file(data_dir, account_id, &state.allowlist)
}

/// Writes the account's sandbox state atomically (staging + rename)
/// under the settings transaction lock.
pub fn save_account_sandbox(
    data_dir: &Path,
    account_id: &str,
    state: &SandboxState,
) -> Result<(), String> {
    let _lock = super::transaction::acquire(data_dir, super::transaction::default_wait())
        .map_err(|error| error.to_string())?;
    save_unlocked(data_dir, account_id, state)
}

/// Adds one domain (normalized) to an allowlist in place; returns
/// false when it was already there.
pub fn allowlist_add(state: &mut SandboxState, domain: &str) -> bool {
    match normalize_domain(domain) {
        Some(domain) if !state.allowlist.contains(&domain) => {
            state.allowlist.push(domain);
            true
        }
        _ => false,
    }
}

/// Removes one domain from an allowlist in place; returns false
/// when it was not there.
pub fn allowlist_remove(state: &mut SandboxState, domain: &str) -> bool {
    match normalize_domain(domain) {
        Some(domain) => {
            let before = state.allowlist.len();
            state.allowlist.retain(|entry| entry != &domain);
            state.allowlist.len() != before
        }
        None => false,
    }
}

/// The proxy environment a restricted sandbox's shell and stdio
/// servers inherit: every well-behaved client (apt, npm, pip,
/// curl) honors these; the internal network has no other route.
pub fn proxy_env(account_id: &str) -> Vec<String> {
    let proxy = format!("http://{}:3128", crate::sandbox::proxy_name(account_id));
    vec![
        format!("HTTP_PROXY={proxy}"),
        format!("HTTPS_PROXY={proxy}"),
        format!("http_proxy={proxy}"),
        format!("https_proxy={proxy}"),
        "NO_PROXY=localhost,127.0.0.1".to_owned(),
        "no_proxy=localhost,127.0.0.1".to_owned(),
    ]
}

/// The 3proxy configuration for one account: IP-only auth (the
/// private network is the identity — only this account's box can
/// reach the listener), one allow rule per chunk of allowlist
/// patterns, then deny everything else. A bare entry matches the
/// host and its subdomains; a `*.` entry matches subdomains only,
/// exactly as written. Ports are pinned to 80/443: an allowlisted
/// name is a web endpoint, and an open port field would let the
/// agent reach arbitrary services on allowlisted hosts.
pub fn proxy_config(allowlist: &[String]) -> String {
    let mut patterns: Vec<String> = Vec::new();
    for entry in allowlist {
        if let Some(domain) = entry.strip_prefix("*.") {
            patterns.push(entry.clone());
            patterns.push(domain.to_owned());
        } else {
            patterns.push(entry.clone());
            patterns.push(format!("*.{entry}"));
        }
    }
    let mut out = String::from(
        "# generated by openbutlerd from the account sandbox allowlist; do not edit\n\
         auth iponly\n",
    );
    for chunk in patterns.chunks(16) {
        out.push_str(&format!("allow * * {} 80,443 *\n", chunk.join(",")));
    }
    // No `flush` line: flush binds the accumulated ACLs to services
    // defined BEFORE it, so a flush ahead of the proxy service would
    // leave the proxy ACL-less and allow everything (measured live
    // on Hermes: unlisted domains returned 200 through the proxy).
    out.push_str("deny *\nproxy -p3128\n");
    out
}

/// The seeded allowlist every account starts from: OS update
/// mirrors, language registries, container registries, VCS hosts,
/// provider APIs and everyday reference sites. Sorted, unique;
/// the test suite pins the floor.
pub fn default_allowlist() -> Vec<String> {
    parse_seed_allowlist()
}

const DEFAULT_ALLOWLIST_RAW: &str = include_str!("default-allowlist.txt");

/// Parses the seeded allowlist text: one domain per line, `#`
/// comments and blanks skipped, normalized, deduplicated, sorted.
fn parse_seed_allowlist() -> Vec<String> {
    let mut set = std::collections::BTreeSet::new();
    for line in DEFAULT_ALLOWLIST_RAW.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(domain) = normalize_domain(line) {
            set.insert(domain);
        }
    }
    set.into_iter().collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn the_seed_allowlist_is_broad_sorted_and_unique() {
        let seed = default_allowlist();
        assert!(
            seed.len() >= 200,
            "seed carries at least 200 domains, has {}",
            seed.len()
        );
        let set: BTreeSet<&str> = seed.iter().map(String::as_str).collect();
        assert_eq!(set.len(), seed.len(), "no duplicates");
        let mut sorted = seed.clone();
        sorted.sort();
        assert_eq!(sorted, seed, "seed held sorted");
        for entry in &seed {
            assert!(
                normalize_domain(entry).is_some(),
                "seed entry {entry} is a valid domain"
            );
        }
    }

    #[test]
    fn a_missing_file_is_the_default_state_and_round_trips() {
        let dir = std::env::temp_dir().join(format!(
            "ob-sandbox-state-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let state = load_account_sandbox(&dir, "usr-1", &crate::logging::Logger::discarded())
            .expect("default load");
        assert_eq!(state.network, SandboxNetworkMode::Restricted);
        assert_eq!(state.allowlist, default_allowlist());
        // First load materializes the account's own editable copy.
        let txt_path = dir.join("accounts").join("usr-1").join("allowlist.txt");
        let seeded =
            std::fs::read_to_string(&txt_path).expect("allowlist.txt seeded at first load");
        assert!(seeded.contains("registry.npmjs.org"), "{seeded:.120}");

        let mut edited = state.clone();
        edited.network = SandboxNetworkMode::Restricted;
        assert!(allowlist_add(&mut edited, "Example.COM"));
        assert!(allowlist_add(&mut edited, "*.example.org"));
        assert!(!allowlist_add(&mut edited, "example.com"));
        assert!(allowlist_remove(&mut edited, "example.com"));
        save_account_sandbox(&dir, "usr-1", &edited).expect("save");
        let loaded = load_account_sandbox(&dir, "usr-1", &crate::logging::Logger::discarded())
            .expect("reload");
        assert_eq!(loaded, edited);

        // The file is the truth: a direct edit is picked up on the
        // next load without any daemon-side mutation verb.
        let txt_path = dir.join("accounts").join("usr-1").join("allowlist.txt");
        let mut on_disk = std::fs::read_to_string(&txt_path).expect("txt read");
        on_disk.push_str("edited.example.org\n");
        std::fs::write(&txt_path, on_disk).expect("txt edit");
        let after_edit = load_account_sandbox(&dir, "usr-1", &crate::logging::Logger::discarded())
            .expect("reload after edit");
        assert!(
            after_edit
                .allowlist
                .iter()
                .any(|d| d == "edited.example.org"),
            "a direct txt edit rides the next load"
        );
        let yaml_text =
            std::fs::read_to_string(dir.join("accounts").join("usr-1").join("sandbox.yaml"))
                .expect("yaml read");
        assert!(
            !yaml_text.contains("allowlist"),
            "the yaml carries the mode only: {yaml_text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn proxy_config_denies_everything_but_the_allowlist() {
        let config = proxy_config(&["registry.npmjs.org".to_owned(), "*.github.com".to_owned()]);
        assert!(config.contains("auth iponly"), "{config}");
        assert!(config.contains("registry.npmjs.org"), "{config}");
        assert!(
            config.contains("*.npmjs.org") || config.contains("*.registry.npmjs.org"),
            "{config}"
        );
        assert!(config.contains("*.github.com"), "{config}");
        assert!(config.contains("deny *"), "{config}");
        // Regression pin: a `flush` before the proxy service detaches
        // the ACLs from it (allow-all). The deny must sit directly
        // above the service definition.
        assert!(
            !config.contains("flush"),
            "no flush detaches ACLs: {config}"
        );
        assert!(
            config.contains("deny *\nproxy -p3128"),
            "deny directly precedes the service: {config}"
        );
        assert!(
            config.contains(" 80,443 "),
            "ports pinned to web ports: {config}"
        );
        assert!(config.contains("proxy -p3128"), "{config}");
    }

    #[test]
    fn proxy_env_points_at_the_account_proxy() {
        let env = proxy_env("usr-1");
        assert!(
            env.contains(&"HTTP_PROXY=http://openbutler-proxy-usr-1:3128".to_owned()),
            "{env:?}"
        );
        assert!(env.iter().any(|entry| entry.starts_with("NO_PROXY=")));
    }
}
