//! `docs/api-surface.md` must not lie about the catalog: every action the
//! protocol advertises is named in the inventory, and every row the board
//! marks `done` names real actions.
//!
//! The docs directory is local-only (`/docs/` is gitignored by standing
//! rule), so both tests return early when it is absent - CI runs without
//! it, the local gate enforces it, and a stale topic fails the next local
//! `cargo test` instead of quietly drifting.

use openbutler_protocol::ACTIONS;

/// The untracked topic file, when this checkout has it.
fn api_surface() -> Option<String> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("docs")
        .join("api-surface.md");
    if !path.is_file() {
        eprintln!("docs/api-surface.md is absent (untracked); skipping");
        return None;
    }
    std::fs::read_to_string(path).ok()
}

#[test]
fn every_catalogued_action_is_named_in_the_api_surface() {
    let Some(text) = api_surface() else {
        return;
    };
    let missing: Vec<&str> = ACTIONS
        .iter()
        .filter(|action| !text.contains(&format!("`{}`", action.name)))
        .map(|action| action.name)
        .collect();
    assert!(
        missing.is_empty(),
        "catalogued but never named in docs/api-surface.md: {missing:?}"
    );
}

#[test]
fn every_done_row_names_catalogued_actions() {
    let Some(text) = api_surface() else {
        return;
    };
    for line in text.lines() {
        // | `first` / `second` | status | notes ...
        let mut cells = line.split(" | ");
        let Some(first) = cells.next() else {
            continue;
        };
        let Some(names_part) = first.strip_prefix("| `") else {
            continue;
        };
        let Some(status) = cells.next() else {
            continue;
        };
        let status = status.trim();
        // `removed` and `pending` rows may name actions that do not exist
        // (yet); `done` and `both done` promise the host handles them.
        if !status.contains("done") {
            continue;
        }
        let names: Vec<&str> = names_part
            .split('`')
            .enumerate()
            .filter(|(index, name)| index % 2 == 0 && !name.trim().is_empty())
            .map(|(_, name)| name)
            .collect();
        assert!(
            !names.is_empty(),
            "a done row must name at least one action: {line}"
        );
        for name in names {
            assert!(
                ACTIONS.iter().any(|action| action.name == name),
                "docs mark `{name}` as {status}, but it is not in the protocol catalog"
            );
        }
    }
}
