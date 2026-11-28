//! `skills.list`: the Agent Skills this machine offers.
//!
//! Skills are global: the same list serves every chat, discovered from the
//! bundled directory, the user-level roots and the data directory. There is
//! no per-workspace scope and no default directory to fall back to.
//!
//! Source: `skills.ts` `discoverSkills`/`getSkillRoots`, read 2026-11-26.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use serde_json::{Value, json};

use crate::shape::{kv_line, screen_line, table_lines};
use crate::skills::{discover_skills, skill_roots};

/// Answers the skill table's rows and the scanned roots.
pub fn list(data_dir: &Path, _request: &DaemonRequest) -> Result<Value, String> {
    let skills = discover_skills(data_dir);
    let roots = skill_roots(data_dir);
    // The screen, composed here: the table when skills were found, otherwise
    // the empty note, every root, and the hint. A client prints it.
    let mut lines: Vec<Value> = if skills.is_empty() {
        let mut lines = vec![screen_line("info", "No Agent Skills found.")];
        for root in &roots {
            lines.push(kv_line(
                root.scope.as_str(),
                &root.path.display().to_string(),
            ));
        }
        lines.push(screen_line(
            "info",
            "Add a skill-name/SKILL.md with Agent Skills frontmatter.",
        ));
        lines
    } else {
        let rows: Vec<Vec<String>> = skills
            .iter()
            .map(|skill| {
                vec![
                    skill.name.clone(),
                    skill.scope.as_str().to_owned(),
                    skill.description.clone(),
                    skill.file_path.clone(),
                ]
            })
            .collect();
        table_lines(&["NAME", "SCOPE", "DESCRIPTION", "SKILL FILE"], &rows)
    };
    if lines.is_empty() {
        lines.push(screen_line("info", "No Agent Skills found."));
    }
    Ok(json!({
        "lines": lines,
        "skills": skills
            .iter()
            .map(|skill| json!({
                "name": skill.name,
                "scope": skill.scope.as_str(),
                "description": skill.description,
                "filePath": skill.file_path,
            }))
            .collect::<Vec<_>>(),
        "roots": roots
            .iter()
            .map(|root| json!({
                "scope": root.scope.as_str(),
                "path": root.path.display().to_string(),
            }))
            .collect::<Vec<_>>(),
    }))
}
