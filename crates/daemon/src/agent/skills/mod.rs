//! The skills half of the system-prompt context: roots, discovery and
//! the index the prompt renders (legacy `skills.ts`).
//!
//! Semantics are ported verbatim; the discovery cache (a 5 s perf
//! layer) is deliberately absent until a caller needs it — each
//! render scans the roots once.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::memory::read_guard;

// --- skills -------------------------------------------------------------------

/// Where a skill index line's scope label comes from (legacy scope ranks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
/// Which skill directory the discovery reads (builtin, then user).
pub enum SkillScope {
    Builtin,
    Global,
}

impl SkillScope {
    /// The directory name for the scope.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Global => "global",
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Builtin => 0,
            Self::Global => 1,
        }
    }
}

#[derive(Debug, Clone)]
/// One discovered skill root (directory plus its scope).
pub struct SkillRoot {
    pub path: PathBuf,
    pub scope: SkillScope,
}

/// Metadata only: skill instructions stay unloaded until needed.
#[derive(Debug, Clone)]
/// One discovered skill: name, description, and its SKILL.md body.
pub struct AgentSkill {
    pub name: String,
    pub description: String,
    pub file_path: PathBuf,
    pub scope: SkillScope,
}

const MAX_SKILLS_PER_SCOPE: usize = 128;
const MAX_SKILL_FRONTMATTER_BYTES: usize = 8 * 1024;
const MAX_SKILL_INDEX_CHARS: usize = 8 * 1024;

/// `getSkillRoots`: bundled (when the runtime ships one), then the
/// user-level roots; later roots override duplicate names. `home` and
/// `codex_home` are parameters so tests inject the environment.
pub fn skill_roots(
    data_root: &Path,
    home: &Path,
    codex_home: Option<&Path>,
    builtin: Option<PathBuf>,
) -> Vec<SkillRoot> {
    let codex = codex_home
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    let mut roots = Vec::new();
    if let Some(builtin) = builtin {
        roots.push(SkillRoot {
            path: builtin,
            scope: SkillScope::Builtin,
        });
    }
    roots.extend([
        SkillRoot {
            path: home.join(".claude").join("skills"),
            scope: SkillScope::Global,
        },
        SkillRoot {
            path: home.join(".agents").join("skills"),
            scope: SkillScope::Global,
        },
        SkillRoot {
            path: codex.join("skills"),
            scope: SkillScope::Global,
        },
        SkillRoot {
            path: data_root.join("skills"),
            scope: SkillScope::Global,
        },
    ]);
    roots
}

/// `discoverSkills`: later roots override, scope caps apply to new names
/// only, missing/denied roots are skipped. Errors bubble (the source
/// throws on unexpected IO).
pub fn discover_skills(roots: &[SkillRoot]) -> Result<Vec<AgentSkill>, std::io::Error> {
    let mut skills: std::collections::HashMap<String, AgentSkill> =
        std::collections::HashMap::new();
    let mut scope_counts = std::collections::HashMap::new();
    for root in roots {
        let entries = match fs::read_dir(&root.path) {
            Ok(entries) => entries,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut names: Vec<(String, PathBuf)> = entries
            .flatten()
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.path(),
                )
            })
            .collect();
        names.sort_by(|left, right| left.0.cmp(&right.0));
        for (name, path) in names {
            if !path.is_dir() || !is_skill_name(&name) {
                continue;
            }
            let existing = skills.contains_key(&name);
            if !existing && *scope_counts.get(&root.scope).unwrap_or(&0) >= MAX_SKILLS_PER_SCOPE {
                continue;
            }
            let file_path = path.join("SKILL.md");
            let Some((metadata_name, description)) = read_skill_metadata(&file_path) else {
                continue;
            };
            if metadata_name != name {
                continue;
            }
            if !existing {
                *scope_counts.entry(root.scope).or_insert(0) += 1;
            }
            skills.insert(
                metadata_name,
                AgentSkill {
                    name,
                    description,
                    file_path,
                    scope: root.scope,
                },
            );
        }
    }
    let mut discovered: Vec<AgentSkill> = skills.into_values().collect();
    discovered.sort_by(|left, right| {
        left.scope
            .rank()
            .cmp(&right.scope.rank())
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(discovered)
}

/// `formatSkillIndex`: one line per skill under an 8 KiB budget, with the
/// source's exact accumulation (separator counted after the push).
pub fn format_skill_index(skills: &[AgentSkill]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut length = 0usize;
    for skill in skills {
        let line = format!(
            "- {} [{}]: {} (read {} to load instructions)",
            skill.name,
            skill.scope.as_str(),
            skill.description,
            skill.file_path.display()
        );
        let line_units: usize = line.chars().map(char::len_utf16).sum();
        let separator = usize::from(!lines.is_empty());
        if length + line_units + separator > MAX_SKILL_INDEX_CHARS {
            break;
        }
        lines.push(line);
        // The source counts the separator AFTER the push (`lines.length > 1`).
        length += line_units + usize::from(lines.len() > 1);
    }
    lines.join("\n")
}

/// `readSkillMetadata`: the first 8 KiB, `---` frontmatter, name + trimmed
/// description with the kebab-case and length rules.
fn read_skill_metadata(path: &Path) -> Option<(String, String)> {
    let bytes = read_guard(path)?;
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_SKILL_FRONTMATTER_BYTES)]);
    let frontmatter = frontmatter_of(&head)?;
    let metadata: Value = serde_saphyr::from_str(frontmatter).ok()?;
    let name = metadata.get("name")?.as_str()?.to_owned();
    let description = metadata.get("description")?.as_str()?.trim().to_owned();
    // The budget is the source's `description.length` (UTF-16 units), and
    // `crate::skills` reads the same rule for the action's listing: a byte
    // budget here would hide a skill the listing shows.
    if !is_skill_name(&name) || description.is_empty() || crate::shape::js_len(&description) > 1024
    {
        return None;
    }
    Some((name, description))
}

/// `/^---\r?\n([\s\S]*?)\r?\n---(?:\r?\n|$)/` — the block between the
/// fences, manual so no regex engine is needed.
fn frontmatter_of(source: &str) -> Option<&str> {
    let rest = source
        .strip_prefix("---\n")
        .or_else(|| source.strip_prefix("---\r\n"))?;
    let end = rest.find("\n---").and_then(|index| {
        let after = index + "\n---".len();
        let tail = &rest[after..];
        if tail.is_empty() || tail.starts_with('\n') || tail.starts_with("\r\n") {
            Some(index)
        } else {
            None
        }
    })?;
    Some(rest[..end].trim_end_matches('\r'))
}

/// `isSkillName`: ≤64 chars, kebab-case.
fn is_skill_name(name: &str) -> bool {
    name.len() <= 64
        && !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
}

// --- simple prompt paths ------------------------------------------------------

/// `getOpenButlerSkillDirectory` — the global skill root under data.
pub fn openbutler_skill_dir(data_root: &Path) -> PathBuf {
    data_root.join("skills")
}
