//! `mcp.manage` pins: the per-account screen the source prints, the
//! schema's own refusals, the account resolution rules, and the
//! legacy global set's boot migration.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

mod common;

use common::temp_data_dir;
use openbutler_daemon::auth::UserStore;
use openbutler_daemon::dispatch::{self, Host};
use openbutler_daemon::settings::mcp::{load_account_mcp, migrate_global_mcp};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

/// Seeds the first account (always an admin) and returns its id.
fn seed_admin(dir: &Path, username: &str) -> String {
    UserStore::new(dir)
        .create(username, "correct horse battery")
        .expect("seed admin")
        .id
}

/// Seeds a later account with a role and returns its id.
fn seed_account(dir: &Path, username: &str, role: &str) -> String {
    UserStore::new(dir)
        .add(username, "correct horse battery", role)
        .expect("seed account")
        .id
}

/// One call on a fresh host with the machine identity: every run
/// reloads from disk, the way two CLI invocations would.
fn call(dir: &Path, id: &str, payload: Value) -> DaemonResponse {
    let host = Host::new();
    let mut state = dispatch::DispatchState::new();
    state.trust_machine_identity();
    let mut request = DaemonRequest::new(id, "mcp.manage");
    if let Value::Object(fields) = payload {
        for (key, value) in fields {
            request.payload.insert(key, value);
        }
    }
    dispatch::handle(&host, dir, &mut state, &request)
}

fn ok(dir: &Path, id: &str, payload: Value) -> Value {
    match call(dir, id, payload) {
        DaemonResponse::Success { result, .. } => result,
        DaemonResponse::Failure { error, .. } => panic!("expected success, got {error}"),
    }
}

fn refusal(dir: &Path, id: &str, payload: Value) -> String {
    match call(dir, id, payload) {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got {result}"),
    }
}

fn texts(result: &Value) -> Vec<String> {
    result["lines"]
        .as_array()
        .expect("lines")
        .iter()
        .map(|line| line["text"].as_str().expect("text").to_owned())
        .collect()
}

fn stdio_server() -> Value {
    json!({
        "transport": "stdio",
        "command": "npx",
        "args": ["-y", "server"],
        "env": { "TOKEN": "HOST_TOKEN" },
    })
}

/// A stdio server definition is a command the host spawns on its own
/// machine, so installing or removing one over a remote token would grant
/// process execution the source never granted remotely. Reading stays open.
#[test]
fn a_remote_connection_cannot_install_or_remove_a_server() {
    let dir = temp_data_dir("mcp-remote");
    let alice = seed_admin(&dir, "alice");
    let host = Host::new();

    // Local: the install lands in alice's file, so the remote remove
    // targets something real.
    let mut local = dispatch::DispatchState::new();
    local.trust_machine_identity();
    let mut add = DaemonRequest::new("l1", "mcp.manage");
    add.payload.insert("command".to_owned(), json!("add"));
    add.payload.insert("account".to_owned(), json!("alice"));
    add.payload.insert("serverId".to_owned(), json!("local"));
    add.payload.insert("server".to_owned(), stdio_server());
    let DaemonResponse::Success { .. } = dispatch::handle(&host, &dir, &mut local, &add) else {
        panic!("the local install must land");
    };

    let mut remote = dispatch::DispatchState::new();
    common::admit_as_admin(&mut remote);

    // Reads are still allowed to a remote caller naming the account.
    let mut list = DaemonRequest::new("r1", "mcp.manage");
    list.payload.insert("command".to_owned(), json!("list"));
    list.payload.insert("account".to_owned(), json!("alice"));
    let DaemonResponse::Success { result, .. } = dispatch::handle(&host, &dir, &mut remote, &list)
    else {
        panic!("a remote caller may read the list");
    };
    assert_eq!(
        texts(&result)
            .iter()
            .filter(|line| line.contains("local"))
            .count(),
        1
    );

    // Every mutation is refused, with the one sentence.
    let mut add = DaemonRequest::new("r2", "mcp.manage");
    add.payload.insert("command".to_owned(), json!("add"));
    add.payload.insert("account".to_owned(), json!("alice"));
    add.payload.insert("serverId".to_owned(), json!("remote"));
    add.payload.insert("server".to_owned(), stdio_server());
    let DaemonResponse::Failure { error, .. } = dispatch::handle(&host, &dir, &mut remote, &add)
    else {
        panic!("a remote install must be refused");
    };
    assert_eq!(error, "MCP servers are managed on the host machine only.");

    let mut remove = DaemonRequest::new("r3", "mcp.manage");
    remove.payload.insert("command".to_owned(), json!("remove"));
    remove.payload.insert("account".to_owned(), json!("alice"));
    remove.payload.insert("serverId".to_owned(), json!("local"));
    let DaemonResponse::Failure { error, .. } = dispatch::handle(&host, &dir, &mut remote, &remove)
    else {
        panic!("a remote removal must be refused");
    };
    assert_eq!(error, "MCP servers are managed on the host machine only.");

    // Neither refusal touched the account's file.
    let servers = load_account_mcp(&dir, &alice).expect("account file");
    assert!(servers.contains_key("local"));
    assert!(!servers.contains_key("remote"));
}

#[test]
fn list_answers_the_source_screen() {
    let dir = temp_data_dir("mcp-list-empty");
    seed_admin(&dir, "alice");
    let rendered = texts(&ok(
        &dir,
        "m1",
        json!({ "command": "list", "account": "alice" }),
    ));
    let bar = format!("\u{2500}\u{2500} MCP servers {}", "\u{2500}".repeat(42));
    assert_eq!(rendered[0], bar);
    assert_eq!(rendered[1], "No MCP servers configured.");
    assert_eq!(
        rendered[2],
        "Manage servers with openbutler daemon mcp. Credentials are environment-variable references, not saved values."
    );
    assert_eq!(rendered[3], "");
    assert_eq!(rendered.len(), 4);
}

#[test]
fn a_machine_list_without_an_account_is_refused() {
    let dir = temp_data_dir("mcp-no-account");
    assert_eq!(
        refusal(&dir, "m1n", json!({ "command": "list" })),
        "account is required: name the account with --account <username>."
    );
    assert_eq!(
        refusal(
            &dir,
            "m1u",
            json!({ "command": "add", "account": "nobody", "serverId": "x", "server": stdio_server() })
        ),
        "Unknown account \"nobody\"."
    );
}

#[test]
fn add_persists_answers_and_lists() {
    let dir = temp_data_dir("mcp-add");
    let alice = seed_admin(&dir, "alice");
    let saved = ok(
        &dir,
        "m2",
        json!({ "command": "add", "account": "alice", "serverId": "acme", "server": stdio_server() }),
    );
    assert_eq!(
        texts(&saved),
        vec![
            "Saved MCP server acme. OpenButler will ask before connecting at session start."
                .to_owned()
        ]
    );
    // The account file really moved: a fresh read sees the server.
    let servers = load_account_mcp(&dir, &alice).expect("account file");
    assert!(servers.contains_key("acme"));

    let listed = ok(&dir, "m3", json!({ "command": "list", "account": "alice" }));
    assert_eq!(listed["servers"][0]["id"], "acme");
    assert_eq!(listed["servers"][0]["transport"], "stdio");
    assert_eq!(listed["servers"][0]["endpoint"], "npx -y server");
    let rendered = texts(&listed);
    let row = rendered
        .iter()
        .find(|line| line.starts_with("  acme"))
        .expect("the server row");
    assert!(row.contains("stdio"), "row: {row}");
    assert!(row.contains("npx -y server"), "row: {row}");
}

#[test]
fn add_refuses_a_duplicate_id() {
    let dir = temp_data_dir("mcp-dup");
    seed_admin(&dir, "alice");
    ok(
        &dir,
        "m4",
        json!({ "command": "add", "account": "alice", "serverId": "acme", "server": stdio_server() }),
    );
    assert_eq!(
        refusal(
            &dir,
            "m5",
            json!({ "command": "add", "account": "alice", "serverId": "acme", "server": stdio_server() })
        ),
        "Use a unique id with 1-59 letters, digits, underscores, or dashes."
    );
}

#[test]
fn add_refuses_a_body_the_loader_would() {
    let dir = temp_data_dir("mcp-shape");
    let alice = seed_admin(&dir, "alice");
    assert_eq!(
        refusal(
            &dir,
            "m6",
            json!({ "command": "add", "account": "alice", "serverId": "acme", "server": { "transport": "stdio", "command": "  " } })
        ),
        "mcpServers.acme.command must be a non-empty executable name"
    );
    assert_eq!(
        refusal(
            &dir,
            "m7",
            json!({ "command": "add", "account": "alice", "serverId": "bad id", "server": stdio_server() })
        ),
        "mcpServers.bad id has an invalid server id"
    );
    // Nothing reached the account file.
    assert!(load_account_mcp(&dir, &alice).expect("load").is_empty());
}

#[test]
fn the_sixteenth_server_is_the_last_one() {
    let dir = temp_data_dir("mcp-cap");
    seed_admin(&dir, "alice");
    for index in 0..16 {
        ok(
            &dir,
            &format!("cap-{index}"),
            json!({ "command": "add", "account": "alice", "serverId": format!("s{index}"), "server": stdio_server() }),
        );
    }
    assert_eq!(
        refusal(
            &dir,
            "cap-16",
            json!({ "command": "add", "account": "alice", "serverId": "s16", "server": stdio_server() })
        ),
        "An account holds at most 16 MCP servers."
    );
}

#[test]
fn remove_answers_and_refuses_an_unknown_id() {
    let dir = temp_data_dir("mcp-remove");
    let alice = seed_admin(&dir, "alice");
    ok(
        &dir,
        "m8",
        json!({ "command": "add", "account": "alice", "serverId": "acme", "server": stdio_server() }),
    );
    let removed = ok(
        &dir,
        "m9",
        json!({ "command": "remove", "account": "alice", "serverId": "acme" }),
    );
    assert_eq!(texts(&removed), vec!["Removed MCP server acme.".to_owned()]);
    assert!(load_account_mcp(&dir, &alice).expect("load").is_empty());
    assert_eq!(
        refusal(
            &dir,
            "m10",
            json!({ "command": "remove", "account": "alice", "serverId": "acme" })
        ),
        "mcpServers.acme is not configured."
    );
}

#[test]
fn an_unknown_action_is_refused() {
    let dir = temp_data_dir("mcp-action");
    assert_eq!(
        refusal(&dir, "m11", json!({ "command": "frobnicate" })),
        "mcp.manage action must be list, add, or remove."
    );
}

/// Regression (security hunt): a scoped account signed in on the
/// local pipe once passed both gates with a custom bundle and could
/// install/remove MCP servers — host process definitions. The
/// catalog now gates the whole action on the `mcp.manage` key a
/// member holds only when an admin grants it, so the scoped pipe
/// caller without the key is refused at the gate, list included.
#[test]
fn a_scoped_pipe_account_cannot_install_or_remove_a_server() {
    let dir = temp_data_dir("mcp-scoped-pipe");
    let alice = seed_admin(&dir, "alice");
    let host = Host::new();

    let mut scoped = dispatch::DispatchState::new();
    scoped.set_actor("ses-TEST0000001");
    scoped.set_user(alice.clone());
    scoped.set_role("member");
    scoped.set_capabilities(["settings.manage"].into_iter().map(str::to_owned));

    let mut add = DaemonRequest::new("s1", "mcp.manage");
    add.payload.insert("command".to_owned(), json!("add"));
    add.payload.insert("account".to_owned(), json!("alice"));
    add.payload.insert("serverId".to_owned(), json!("scoped"));
    add.payload.insert("server".to_owned(), stdio_server());
    let DaemonResponse::Failure { error, .. } = dispatch::handle(&host, &dir, &mut scoped, &add)
    else {
        panic!("a scoped pipe install must be refused");
    };
    assert_eq!(error, "Permission denied.");

    let servers = load_account_mcp(&dir, &alice).expect("account file");
    assert!(
        !servers.contains_key("scoped"),
        "the refusal left the account file untouched"
    );

    // Without the key the surface does not exist for this caller,
    // its own list included (the keys precedent).
    let mut list = DaemonRequest::new("s2", "mcp.manage");
    list.payload.insert("command".to_owned(), json!("list"));
    let DaemonResponse::Failure { error, .. } = dispatch::handle(&host, &dir, &mut scoped, &list)
    else {
        panic!("a keyless scoped list must be refused");
    };
    assert_eq!(error, "Permission denied.");
}

#[test]
fn a_scoped_account_cannot_name_another_account() {
    let dir = temp_data_dir("mcp-other-account");
    let alice = seed_admin(&dir, "alice");
    seed_account(&dir, "bob", "member");
    let host = Host::new();

    let mut scoped = dispatch::DispatchState::new();
    scoped.set_actor("ses-TEST0000002");
    scoped.set_user(alice);
    scoped.set_role("admin");
    scoped.set_capabilities(
        ["settings.manage", "mcp.manage"]
            .into_iter()
            .map(str::to_owned),
    );

    let mut list = DaemonRequest::new("s3", "mcp.manage");
    list.payload.insert("command".to_owned(), json!("list"));
    list.payload.insert("account".to_owned(), json!("bob"));
    let DaemonResponse::Failure { error, .. } = dispatch::handle(&host, &dir, &mut scoped, &list)
    else {
        panic!("naming another account must be refused");
    };
    assert_eq!(error, "Cannot manage another account's MCP servers.");
}

fn legacy_settings(dir: &Path) {
    std::fs::write(
        dir.join("settings.yaml"),
        "mcpServers:\n  acme:\n    transport: stdio\n    command: npx\n    args: [-y, server]\n",
    )
    .expect("legacy settings");
}

#[test]
fn the_legacy_global_set_migrates_to_the_single_admin() {
    let dir = temp_data_dir("mcp-migrate-one");
    let alice = seed_admin(&dir, "alice");
    legacy_settings(&dir);

    let sentence = migrate_global_mcp(&dir)
        .expect("migration")
        .expect("a set moved");
    assert!(sentence.contains("alice"), "{sentence}");
    let servers = load_account_mcp(&dir, &alice).expect("account file");
    assert!(servers.contains_key("acme"), "the legacy set moved");

    // The legacy key is saved away and a second boot migrates nothing.
    let text = std::fs::read_to_string(dir.join("settings.yaml")).expect("settings");
    assert!(!text.contains("mcpServers"), "the key dropped: {text}");
    assert_eq!(migrate_global_mcp(&dir).expect("again"), None);
}

#[test]
fn the_legacy_global_set_drops_without_a_single_admin() {
    let dir = temp_data_dir("mcp-migrate-many");
    let alice = seed_admin(&dir, "alice");
    seed_account(&dir, "bob", "admin");
    legacy_settings(&dir);

    assert_eq!(migrate_global_mcp(&dir).expect("migration"), None);
    assert!(
        load_account_mcp(&dir, &alice).expect("load").is_empty(),
        "no account inherits an ambiguous global set"
    );
    let text = std::fs::read_to_string(dir.join("settings.yaml")).expect("settings");
    assert!(
        !text.contains("mcpServers"),
        "the key still dropped: {text}"
    );
}

/// The granted permission in action: a member holding `mcp.manage`
/// installs, lists and removes from its own account without the
/// machine identity — remotely, through the same handler rules.
#[test]
fn a_capability_holder_manages_its_own_set_remotely() {
    let dir = temp_data_dir("mcp-self-service");
    let alice = seed_admin(&dir, "alice");
    let host = Host::new();

    let mut remote = dispatch::DispatchState::new();
    remote.set_remote(true);
    remote.set_actor("ses-TEST0000003");
    remote.set_user(alice.clone());
    remote.set_role("member");
    remote.set_capabilities(["mcp.manage".to_owned()]);

    let mut add = DaemonRequest::new("s1", "mcp.manage");
    add.payload.insert("command".to_owned(), json!("add"));
    add.payload.insert("account".to_owned(), json!("alice"));
    add.payload.insert("serverId".to_owned(), json!("acme"));
    add.payload.insert("server".to_owned(), stdio_server());
    let response = dispatch::handle(&host, &dir, &mut remote, &add);
    let DaemonResponse::Success { result, .. } = &response else {
        panic!("a capability holder installs its own server remotely: {response:?}");
    };
    assert_eq!(
        texts(result),
        vec![
            "Saved MCP server acme. OpenButler will ask before connecting at session start."
                .to_owned()
        ]
    );
    assert!(
        load_account_mcp(&dir, &alice)
            .expect("load")
            .contains_key("acme")
    );

    let mut remove = DaemonRequest::new("s2", "mcp.manage");
    remove.payload.insert("command".to_owned(), json!("remove"));
    remove.payload.insert("serverId".to_owned(), json!("acme"));
    let response = dispatch::handle(&host, &dir, &mut remote, &remove);
    let DaemonResponse::Success { result, .. } = &response else {
        panic!("a capability holder removes its own server remotely: {response:?}");
    };
    assert_eq!(texts(result), vec!["Removed MCP server acme.".to_owned()]);
    assert!(load_account_mcp(&dir, &alice).expect("load").is_empty());
}

fn write_sandbox_setting(dir: &Path, on: bool) {
    std::fs::write(
        dir.join("settings.yaml"),
        format!("daemon:\n  agentSandbox: {}\n", on),
    )
    .expect("settings");
}

#[test]
fn stdio_definitions_wrap_docker_exec_when_the_sandbox_is_on() {
    let dir = temp_data_dir("mcp-wrap");
    let alice = seed_admin(&dir, "alice");
    ok(
        &dir,
        "w1",
        json!({ "command": "add", "account": "alice", "serverId": "acme", "server": { "transport": "stdio", "command": "npx", "args": ["-y", "server"], "env": { "MY_PATH": "PATH" } } }),
    );
    write_sandbox_setting(&dir, true);

    let defs = openbutler_daemon::settings::mcp::resolved_definitions(
        &dir,
        &alice,
        &openbutler_daemon::logging::Logger::discarded(),
    )
    .expect("resolved");
    assert_eq!(defs.len(), 1);
    let def = &defs[0];
    assert_eq!(def.command.as_deref(), Some("docker"));
    assert_eq!(def.args[0], "exec");
    assert!(def.args.contains(&"-i".to_owned()));
    assert!(
        def.args.contains(&"openbutler".to_owned()),
        "{:?}",
        def.args
    );
    assert!(
        def.args.iter().any(|arg| arg.starts_with("MY_PATH=")),
        "resolved env rides -e pairs: {:?}",
        def.args
    );
    assert!(
        def.args
            .iter()
            .any(|arg| arg.starts_with("npm_config_cache=/home/openbutler/.npm")),
        "the npm cache sits on the mount: {:?}",
        def.args
    );
    assert!(
        def.args
            .iter()
            .any(|arg| arg.contains("openbutler-sandbox")),
        "the account container is named: {:?}",
        def.args
    );
    assert_eq!(
        def.args.last().expect("server"),
        "server",
        "original args tail"
    );
    assert!(def.env.is_empty(), "values never also ride the env map");
}

#[test]
fn stdio_definitions_drop_when_the_sandbox_is_off() {
    let dir = temp_data_dir("mcp-nosandbox");
    let alice = seed_admin(&dir, "alice");
    ok(
        &dir,
        "w2",
        json!({ "command": "add", "account": "alice", "serverId": "acme", "server": stdio_server() }),
    );
    // No agentSandbox setting: the feature is off, so the stdio
    // definition resolves to nothing instead of a host spawn.
    let defs = openbutler_daemon::settings::mcp::resolved_definitions(
        &dir,
        &alice,
        &openbutler_daemon::logging::Logger::discarded(),
    )
    .expect("resolved");
    assert!(defs.is_empty(), "no host fallback: {defs:?}");
}
