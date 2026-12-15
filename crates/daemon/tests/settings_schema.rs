//! The settings schema layer at the load surface: closed parsers, exact
//! refusal wording, secret merge, and the shared listen-target rule.
//!
//! Fail-before pins ported from the settings contract (settings.ts L226-L1150
//! and listen-target.ts, read 2026-11-16): a typo must fail at load with the
//! known set named, ranges refuse by name, and the secret file never leaks
//! into the public document.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};

use openbutler_daemon::listen_target::parse_listen_target;
use openbutler_daemon::settings::{
    ApprovalPolicy, ApprovalsReviewer, GranularPolicy, PolicyTriple, SandboxMode, SettingsError,
    Theme, load_secrets, load_settings, save_settings,
};

/// A scratch data directory; each test owns its own files.
fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ob-settings-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// An absolute path that satisfies the host rule on every platform the
/// suite runs on (the fixtures must load on Windows and Linux alike).
fn absolute_root() -> &'static str {
    if cfg!(windows) { r"C:\work" } else { "/work" }
}

fn put(root: &Path, name: &str, body: &str) {
    fs::write(root.join(name), body).unwrap();
}

fn load_err(root: &Path) -> String {
    load_settings(root).unwrap_err().to_string()
}

const KNOWN_TOP: &str = "providers, providerOrder, reasoning, showReasoning, theme, approvalMode, sandboxMode, approvalPolicy, approvalsReviewer, autoReviewTimeoutSeconds, autoReviewProvider, autoReviewModel, roles, approvalTimeoutSeconds, commandShell, trustedPaths, updateEnabled, defaultWorkspaceRoot, daemon, team, telegram, mcpServers, defaultProvider, defaultModel, custodian";

const KNOWN_PROVIDER: &str = "enabled, keys, keySlots, models, url, npm, options, routing, modelRouting, payload, modelSpecs";

#[test]
fn missing_files_load_the_empty_machine() {
    let root = scratch("defaults");
    let settings = load_settings(&root).expect("absent files are defaults");
    assert!(settings.providers.is_empty());
    assert!(settings.provider_order.is_empty());
    assert_eq!(settings.policy_triple(), PolicyTriple::WORKSPACE);
    assert!(settings.roles.is_none());

    let secrets = load_secrets(&root).expect("absent secrets are empty");
    assert!(secrets.providers.is_empty());
}

#[test]
fn an_empty_document_is_defaults() {
    let root = scratch("empty");
    put(&root, "settings.yaml", "\n");
    let settings = load_settings(&root).expect("null document is defaults");
    assert!(settings.providers.is_empty());
    assert_eq!(settings.policy_triple(), PolicyTriple::WORKSPACE);
}

#[test]
fn a_non_mapping_document_names_the_file() {
    let root = scratch("seq");
    put(&root, "settings.yaml", "- one\n- two\n");
    let error = load_err(&root);
    let expected = format!("{} must be a mapping", root.join("settings.yaml").display());
    assert_eq!(error, expected);
}

#[test]
fn an_unknown_top_level_key_is_named_with_the_known_set() {
    let root = scratch("typo");
    put(&root, "settings.yaml", "defualtModel: x\n");
    let error = load_err(&root);
    assert_eq!(
        error,
        format!("defualtModel is not a setting openbutler knows (known: {KNOWN_TOP})")
    );
}

#[test]
fn a_full_document_parses_every_section() {
    let root = scratch("full");
    put(
        &root,
        "settings.yaml",
        &r#"providers:
  test-provider:
    enabled: true
    keys:
      - old-split-key
    models:
      - gpt-x
      - gpt-x
    url: https://gateway.example
    npm: "@ai-sdk/openai"
    options:
      region: eu
    routing:
      pinned: test-pin
  orphan:
    enabled: false
providerOrder:
  - test-provider
  - ghost
defaultProvider: test-provider
defaultModel: gpt-x
reasoning: high:2026-01-01
showReasoning: false
theme: System
approvalMode: auto-review
autoReviewTimeoutSeconds: 30
autoReviewProvider: test-provider
autoReviewModel: gpt-x
roles:
  custodian:
    provider: test-provider
    model: gpt-x
approvalTimeoutSeconds: 120
commandShell: pwsh
defaultWorkspaceRoot: C:\work
daemon:
  listen: 127.0.0.1:45278
team:
  role: member
  teamName: Family
  memberName: node-a
  hubHost: 100.64.0.9
  hubPort: 45279
custodian:
  provider: test-provider
  model: gpt-x
  contextLimitTokens: 200000
  reportLine: true
  reportTurnGapSeconds: 0
"#
        .replace(r"C:\work", absolute_root()),
    );
    let settings = load_settings(&root).expect("the full document parses");

    let provider = &settings.providers["test-provider"];
    assert!(provider.enabled);
    assert_eq!(provider.keys, vec!["old-split-key"]);
    assert_eq!(provider.models.as_deref(), Some(&["gpt-x".to_owned()][..]));
    assert_eq!(provider.url.as_deref(), Some("https://gateway.example"));
    assert_eq!(provider.npm.as_deref(), Some("@ai-sdk/openai"));
    assert_eq!(provider.options.as_ref().unwrap()["region"], "eu");
    assert_eq!(provider.routing.as_ref().unwrap()["pinned"], "test-pin");
    assert!(!settings.providers["orphan"].enabled);

    // Order keeps only real providers; a missing one is appended.
    assert_eq!(settings.provider_order, ["test-provider", "orphan"]);
    assert_eq!(settings.reasoning.as_deref(), Some("high:2026-01-01"));
    assert_eq!(settings.show_reasoning, Some(false));
    assert_eq!(settings.theme, Some(Theme::System));
    assert_eq!(settings.policy_triple(), PolicyTriple::AUTO_REVIEW);
    assert_eq!(settings.auto_review_timeout_seconds, Some(30));
    assert_eq!(settings.approval_timeout_seconds, Some(120));
    assert_eq!(settings.command_shell.as_deref(), Some("pwsh"));

    // Legacy single-purpose fields ingest into roles; custodian pair stays too.
    let roles = settings.roles.as_ref().unwrap();
    assert_eq!(roles["review"].provider, "test-provider");
    assert_eq!(roles["review"].model, "gpt-x");
    assert_eq!(roles["custodian"].provider, "test-provider");

    assert_eq!(
        settings.daemon.as_ref().unwrap().listen.as_deref(),
        Some("127.0.0.1:45278")
    );

    let custodian = settings.custodian.as_ref().unwrap();
    assert_eq!(custodian.provider.as_deref(), Some("test-provider"));
    assert_eq!(custodian.context_limit_tokens, Some(200_000));
    assert_eq!(custodian.report_line, Some(true));
    assert_eq!(custodian.report_turn_gap_seconds, Some(0));
    // workerCaps absent → no block; present → per-field defaults.
    assert!(custodian.worker_caps.is_none());
}

#[test]
fn worker_caps_fill_per_field_with_defaults_when_the_block_is_present() {
    let root = scratch("caps");
    put(
        &root,
        "settings.yaml",
        "custodian:\n  workerCaps:\n    depth: 3\n",
    );
    let settings = load_settings(&root).expect("caps parse");
    let caps = settings
        .custodian
        .as_ref()
        .unwrap()
        .worker_caps
        .as_ref()
        .unwrap();
    assert_eq!(caps.depth, 3);
    assert_eq!(caps.per_session, 8);
    assert_eq!(caps.per_worker_parent, 2);
    assert_eq!(caps.per_machine, 10);
}

#[test]
fn legacy_approval_mode_migrates_onto_the_axes() {
    let cases: [(&str, PolicyTriple); 4] = [
        ("workspace", PolicyTriple::WORKSPACE),
        ("ask", PolicyTriple::WORKSPACE),
        ("auto-review", PolicyTriple::AUTO_REVIEW),
        ("full-access", PolicyTriple::FULL_ACCESS),
    ];
    for (spelling, expected) in cases {
        let root = scratch(&format!("legacy-{spelling}"));
        put(
            &root,
            "settings.yaml",
            &format!("approvalMode: {spelling}\n"),
        );
        let settings = load_settings(&root).expect("legacy spelling loads");
        assert_eq!(
            settings.policy_triple(),
            expected,
            "{spelling} maps exactly, danger never inherited"
        );
    }

    // An invalid legacy value still refuses, with the updated sentence.
    let root = scratch("legacy-invalid");
    put(&root, "settings.yaml", "approvalMode: yolo\n");
    assert_eq!(
        load_err(&root),
        "approvalMode must be workspace, ask, auto-review, or full-access"
    );
}

#[test]
fn the_new_axis_keys_win_over_the_legacy_key() {
    let root = scratch("axes-win");
    put(
        &root,
        "settings.yaml",
        "approvalMode: full-access\nsandboxMode: read-only\napprovalsReviewer: auto-review\n",
    );
    let settings = load_settings(&root).expect("mixed document loads");
    assert_eq!(
        settings.policy_triple(),
        PolicyTriple {
            sandbox_mode: SandboxMode::ReadOnly,
            approval_policy: ApprovalPolicy::Never,
            approvals_reviewer: ApprovalsReviewer::AutoReview,
        },
        "new keys win axis by axis; the legacy approvalPolicy axis stands"
    );
}

#[test]
fn the_granular_object_parses_closed_and_complete() {
    let root = scratch("granular");
    put(
        &root,
        "settings.yaml",
        "approvalPolicy:\n  granular:\n    sandboxApproval: false\n    rules: true\n    mcp: false\n    requestPermissions: true\n    skillScripts: false\n",
    );
    let settings = load_settings(&root).expect("granular loads");
    assert_eq!(
        settings.approval_policy,
        ApprovalPolicy::Granular(GranularPolicy {
            sandbox_approval: false,
            rules: true,
            mcp: false,
            request_permissions: true,
            skill_scripts: false,
        })
    );

    // A missing category, an extra key, and a bare `granular` word all
    // refuse with the one sentence.
    for body in [
        "approvalPolicy:\n  granular:\n    sandboxApproval: false\n",
        "approvalPolicy:\n  granular:\n    sandboxApproval: false\n    rules: true\n    mcp: true\n    requestPermissions: true\n    skillScripts: true\n    extra: true\n",
        "approvalPolicy: granular\n",
        "approvalPolicy: sometimes\n",
    ] {
        put(&root, "settings.yaml", body);
        assert_eq!(
            load_err(&root),
            "approvalPolicy must be on-request, never, or granular",
            "{body}"
        );
    }

    put(&root, "settings.yaml", "sandboxMode: yolo\n");
    assert_eq!(
        load_err(&root),
        "sandboxMode must be read-only, workspace-write, or danger-full-access"
    );
    put(&root, "settings.yaml", "approvalsReviewer: robot\n");
    assert_eq!(
        load_err(&root),
        "approvalsReviewer must be user or auto-review"
    );
}

#[test]
fn saving_writes_the_axes_and_drops_the_legacy_key() {
    let root = scratch("axes-save");
    put(&root, "settings.yaml", "approvalMode: full-access\n");
    let mut loaded = load_settings(&root).expect("legacy loads");
    save_settings(&root, &mut loaded).expect("save");
    let yaml = fs::read_to_string(root.join("settings.yaml")).unwrap();
    assert!(yaml.contains("sandboxMode: workspace-write"), "{yaml}");
    assert!(yaml.contains("approvalPolicy: never"), "{yaml}");
    assert!(yaml.contains("approvalsReviewer: user"), "{yaml}");
    assert!(
        !yaml.contains("approvalMode:"),
        "the legacy key is dropped on save: {yaml}"
    );
    let again = load_settings(&root).expect("reload after save");
    assert_eq!(again.policy_triple(), PolicyTriple::FULL_ACCESS);
}

#[test]
fn validation_refuses_by_name_and_range() {
    let root = scratch("ranges");

    put(&root, "settings.yaml", "reasoning: bad id!\n");
    assert_eq!(
        load_err(&root),
        "reasoning must be a valid model variant id"
    );

    put(&root, "settings.yaml", "theme: Solarized\n");
    assert_eq!(load_err(&root), "theme must be Dark, Light, or System");

    put(&root, "settings.yaml", "autoReviewTimeoutSeconds: 4\n");
    assert_eq!(
        load_err(&root),
        "autoReviewTimeoutSeconds must be a whole number of seconds between 5 and 600."
    );

    put(&root, "settings.yaml", "approvalTimeoutSeconds: 601\n");
    assert_eq!(
        load_err(&root),
        "approvalTimeoutSeconds must be a whole number of seconds between 5 and 600."
    );

    put(
        &root,
        "settings.yaml",
        "autoReviewProvider: test-provider\n",
    );
    assert_eq!(
        load_err(&root),
        "autoReviewProvider and autoReviewModel must both be non-empty strings, or both omitted."
    );

    put(
        &root,
        "settings.yaml",
        "custodian:\n  contextLimitTokens: 4000\n",
    );
    assert_eq!(
        load_err(&root),
        "custodian.contextLimitTokens must be a whole number between 10000 and 2000000."
    );

    put(
        &root,
        "settings.yaml",
        "custodian:\n  workerCaps:\n    perWorkerParent: 9\n",
    );
    assert_eq!(
        load_err(&root),
        "custodian.workerCaps.perWorkerParent must be a whole number between 0 and 8."
    );

    // The default workspace is gone: an old key still loads, and a value that
    // would have been rejected is simply not read.
    put(
        &root,
        "settings.yaml",
        "defaultWorkspaceRoot: relative/path\n",
    );
    load_settings(&root).expect("a removed key is accepted and ignored");

    put(
        &root,
        "settings.yaml",
        "telegram:\n  tokenEnv: 7123-literal-token\n",
    );
    load_settings(&root).expect("a removed key is accepted and ignored");
}

#[test]
fn schedules_are_not_settings_anymore() {
    let root = scratch("schedules-left-settings");
    let abs = absolute_root();

    // The document half moved to `schedules.json`; a settings file that
    // still carries the old key is refused by name (design ruling
    // 2026-11-18: schedules are records, not configuration).
    put(
        &root,
        "settings.yaml",
        "schedules:\n  - id: ok\n    name: n\n    instruction: i\n    trigger: {adapter: daily, options: {}}\n",
    );
    assert_eq!(
        load_err(&root),
        format!("schedules is not a setting openbutler knows (known: {KNOWN_TOP})")
    );

    let _ = abs;
    put(
        &root,
        "settings.yaml",
        "backgroundTasks:\n  - id: ok\n    name: n\n    instruction: i\n    trigger: {adapter: daily, options: {}}\n",
    );
    assert_eq!(
        load_err(&root),
        format!("backgroundTasks is not a setting openbutler knows (known: {KNOWN_TOP})")
    );
}

#[test]
fn providers_are_a_closed_schema() {
    let root = scratch("providers");

    put(
        &root,
        "settings.yaml",
        "providers:\n  test-provider:\n    enabld: true\n",
    );
    assert_eq!(
        load_err(&root),
        format!(
            "providers.test-provider.enabld is not a setting openbutler knows (known: {KNOWN_PROVIDER})"
        )
    );

    put(
        &root,
        "settings.yaml",
        "providers:\n  test-provider:\n    models:\n      - \"\"\n",
    );
    assert_eq!(
        load_err(&root),
        "providers.test-provider.models must contain at most 512 non-empty model IDs under 512 characters each."
    );

    put(
        &root,
        "settings.yaml",
        "providers:\n  test-provider:\n    modelSpecs:\n      gpt-x:\n        contxt: 1000\n",
    );
    assert_eq!(
        load_err(&root),
        "providers.test-provider.modelSpecs.gpt-x.contxt is not a model spec openbutler knows (known: name, context, output, reasoning, payload)"
    );
}

#[test]
fn option_bags_are_bounded_and_refuse_prototype_keys() {
    let root = scratch("options");

    put(
        &root,
        "settings.yaml",
        "providers:\n  test-provider:\n    options:\n      __proto__:\n        polluted: true\n",
    );
    assert_eq!(
        load_err(&root),
        "providers.test-provider.options.__proto__ is not an allowed option name."
    );

    let big = "x".repeat(16_001);
    put(
        &root,
        "settings.yaml",
        &format!("providers:\n  test-provider:\n    options:\n      blob: {big}\n"),
    );
    let error = load_err(&root);
    assert!(
        error.starts_with(
            "providers.test-provider.options must serialize under 16000 characters (got "
        ),
        "unexpected: {error}"
    );
}

#[test]
fn legacy_global_mcp_servers_are_accepted_and_ignored() {
    let root = scratch("mcp-legacy");

    // The global key left the settings document: even a shape the old
    // closed parser refused loads untouched now. Boot migration moves
    // valid legacy sets to the single admin's per-account file (or
    // drops them); per-entry validation lives in the account file's
    // own parser (mcp_manage pins).
    put(
        &root,
        "settings.yaml",
        "mcpServers:\n  a:\n    transport: tcp\n    colour: red\n",
    );
    load_settings(&root).expect("a legacy global set is tolerated, not parsed");
}

#[test]
fn command_shell_accepts_presets_and_paths() {
    let root = scratch("shell");
    put(&root, "settings.yaml", "commandShell: pwsh\n");
    let settings = load_settings(&root).expect("preset loads");
    assert_eq!(settings.command_shell.as_deref(), Some("pwsh"));

    put(&root, "settings.yaml", "commandShell: C:/tools/sh.exe\n");
    let settings = load_settings(&root).expect("path loads");
    assert_eq!(settings.command_shell.as_deref(), Some("C:/tools/sh.exe"));

    put(&root, "settings.yaml", "commandShell: fish\n");
    assert_eq!(
        load_err(&root),
        "commandShell must be one of auto, pwsh, powershell, cmd, git-bash, wsl, bash, zsh, sh or an executable path"
    );
}

#[test]
fn secrets_parse_only_their_own_known_keys() {
    let root = scratch("secrets");
    put(&root, "config.yaml", "sessionToken: nope\n");
    let error = load_secrets(&root).unwrap_err().to_string();
    assert_eq!(
        error,
        "sessionToken is not a secret openbutler knows (known: providers, teamTicket, modal)"
    );

    put(&root, "config.yaml", "- not\n- a mapping\n");
    let error = load_secrets(&root).unwrap_err().to_string();
    assert_eq!(
        error,
        format!("{} must be a mapping", root.join("config.yaml").display())
    );

    put(
        &root,
        "config.yaml",
        "providers:\n  test-provider:\n    keys:\n      - secret-1\nteamTicket: t-123\n",
    );
    let secrets = load_secrets(&root).expect("secrets load");
    assert_eq!(secrets.providers["test-provider"].keys, vec!["secret-1"]);
    // The team ticket left the product: a legacy document carrying it
    // still parses, and the value is ignored (removed-key rule).
}

#[test]
fn trusted_paths_round_trip_through_the_document() {
    let root = scratch("trusted");
    put(
        &root,
        "settings.yaml",
        "trustedPaths:\n  - /home/u/project\n  - /var/data\n",
    );
    let settings = load_settings(&root).expect("the list parses");
    assert_eq!(
        settings.trusted_paths.as_deref(),
        Some(&["/home/u/project".to_owned(), "/var/data".to_owned()][..]),
        "the entries load in order"
    );

    // The save half: the list survives a round trip through the
    // document the daemon writes.
    let mut loaded = load_settings(&root).expect("reload");
    save_settings(&root, &mut loaded).expect("save");
    let again = load_settings(&root).expect("reload after save");
    assert_eq!(again.trusted_paths, loaded.trusted_paths);

    // A wrong shape is refused by name (never silently dropped).
    put(&root, "settings.yaml", "trustedPaths: /home/u\n");
    let error = load_err(&root);
    assert!(error.contains("trustedPaths"), "{error}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn secrets_merge_unites_keys_and_creates_config_only_providers() {
    let root = scratch("merge");
    put(
        &root,
        "settings.yaml",
        "providers:\n  test-provider:\n    keys:\n      - public-side-key\n",
    );
    put(
        &root,
        "config.yaml",
        "providers:\n  test-provider:\n    keys:\n      - config-side-key\n  onlysecrets:\n    keys:\n      - k\n",
    );
    let settings = load_settings(&root).expect("merge loads");
    let stored = &settings.providers["test-provider"];
    assert_eq!(stored.keys, ["config-side-key", "public-side-key"]);
    // The config-only provider is created enabled and joins the order.
    let only = &settings.providers["onlysecrets"];
    assert!(only.enabled);
    assert_eq!(only.keys, ["k"]);
    assert_eq!(settings.provider_order, ["test-provider", "onlysecrets"]);
}

#[test]
fn listen_target_accepts_tailnet_and_loopback_only() {
    let parsed = parse_listen_target("100.64.0.5:45280").expect("tailnet parses");
    assert_eq!((parsed.host.as_str(), parsed.port), ("100.64.0.5", 45280));

    let parsed = parse_listen_target(" 127.0.0.1:1 ").expect("loopback parses");
    assert_eq!(parsed.port, 1);

    let error = parse_listen_target("0.0.0.0:45280")
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "0.0.0.0 is not a tailnet address. The daemon binds the tailnet or loopback only; 0.0.0.0 and public addresses are refused."
    );

    let error = parse_listen_target("100.128.0.1:45280")
        .unwrap_err()
        .to_string();
    assert!(
        error.starts_with("100.128.0.1 is not a tailnet address."),
        "unexpected: {error}"
    );

    let error = parse_listen_target("45280").unwrap_err().to_string();
    assert_eq!(
        error,
        format!(
            "--listen needs an IPv4 address and port, e.g. 100.64.0.5:{} (got \"45280\").",
            openbutler_protocol::DEFAULT_LISTEN_PORT
        )
    );

    let error = parse_listen_target("100.64.0.5:70000")
        .unwrap_err()
        .to_string();
    assert_eq!(error, "Listen port 70000 is out of range 1-65535.");
}

#[test]
fn daemon_listen_validates_through_the_shared_rule() {
    let root = scratch("daemon-listen");
    put(
        &root,
        "settings.yaml",
        "daemon:\n  listen: 100.128.0.1:45280\n",
    );
    let error = load_err(&root);
    assert!(
        error.starts_with("100.128.0.1 is not a tailnet address."),
        "unexpected: {error}"
    );

    put(&root, "settings.yaml", "daemon:\n  extra: 1\n");
    assert_eq!(
        load_err(&root),
        "extra is not a daemon setting openbutler knows (known: listen, agentSandbox, backupKeep, backupSchedule)"
    );
}

#[test]
fn malformed_yaml_fails_loudly() {
    let root = scratch("malformed");
    put(&root, "settings.yaml", "providers: [unclosed\n");
    let error: Result<_, SettingsError> = load_settings(&root);
    assert!(
        error.is_err(),
        "a broken document must not load as defaults"
    );
}
