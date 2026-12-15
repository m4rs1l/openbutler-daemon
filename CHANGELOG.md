# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.6] - 2026-12-15

### Fixed

- Runtime diagnostics now land in the structured log instead of
  process stderr: connection lease re-verification, dispatch
  panics, connection drops, MCP discovery and definition load
  failures, sandbox heal failures, ledger open/write failures,
  legacy session import failures, and OAuth token failures all
  carry a level, a catalogued event name, and redaction.
- The host fallback logger writes to a stderr sink instead of
  discarding records before the real logger is installed.
- Sandbox lifecycle audits no longer record read-only inspect and
  successful exec operations; failures still reach the chain.
- Quiet scheduled update checks (up to date, updates disabled)
  are recorded in the log instead of the audit chain.

### Changed

- Startup lifecycle lines are written once, through the logger,
  instead of being mirrored between stderr and the log.
- A source-scan ratchet pins direct stderr printing to the
  pre-logger boot paths, the audit sink's own failure, and the
  credential store's pre-logger failure.

## [0.2.5] - 2026-12-15

### Fixed

- Restricted sandbox egress now enforces the allowlist: the
  generated 3proxy configuration no longer puts a `flush` between
  the ACL rules and the proxy service, which detached the rules
  from the service and let every destination through.
- Path resolution through existing parents carries `..`
  components in a still-missing tail instead of abandoning the
  resolution, so lexical and resolved spellings agree again.
- Seatbelt granted roots are canonicalized before quoting so
  symlinked spellings match the resolved paths the sandbox sees.

### Added

- Origin executors report hosted-definition changes live
  (`executor.hosted-changed`): a definition added or removed on
  the client machine reaches the next session without an
  executor restart.

## [0.2.4] - 2026-12-15

### Fixed

- Sandbox lifecycle in Restricted mode: the internal network is now
  ensured before the agent container is created against it. Fresh
  accounts (and image-drift recreates) previously wedged in Created
  with "network not found" because start ran before reconcile ever
  created the network or its proxy.
- Path resolution through existing parents carries `..` components
  in a still-missing tail instead of abandoning the resolution, so
  lexical and resolved spellings of the same path agree again (the
  macOS /home firmlink whitelist miss).
- Seatbelt granted roots are canonicalized before quoting so
  symlinked spellings match the resolved paths the sandbox sees.

## [0.2.3] - 2026-12-14

### Added

- Per-account MCP servers: definitions live per account, tools are
  discovered and called through the sidecar pool under
  `daemon__` / `client__` names, stdio servers run inside the
  account's agent computer, and a new `mcp.manage` capability
  governs who may manage a set.
- HTTP MCP OAuth: protected-resource and authorization-server
  discovery, dynamic client registration or pre-registered
  credentials from env references, PKCE, refresh rotation; tokens
  live in the credential store, never in definitions.
- Origin-scope MCP: a client machine's executor reports its local
  servers at subscribe and serves them over a byte relay; sessions
  are reused across turns while the definition hash is unchanged,
  and HTTP origin servers are dialed by the executor itself (TLS
  terminated there, header values never leave that machine).
- Live tool output: every backend streams into one sink, so
  attached clients watch a running entry grow while the agent
  still receives only the final result.
- Sandbox network modes per account (off / restricted / open)
  with a per-account egress proxy in restricted mode and a seeded
  386-domain allowlist kept in each account's editable
  `allowlist.txt`. Restricted is the default mode.
- Basic tools (python3, pip, git, curl, uv) install at sandbox
  start when a network route answers.

### Changed

- The setup wizard and the default provider/model concept are
  gone: sessions carry an explicit provider/model pair, providers
  and models are managed by one-shot commands, and `settings.setup`
  upserts and removes providers atomically.
- The executor door negotiates its version at subscribe; job
  frames are typed (including cancel) and stamped at the
  negotiated version. The daemon translates workspace tools into
  origin shell commands in the origin's declared dialect.
- Stream clocks: first-event and inter-event windows are 15
  minutes, reset by every routed event; the sidecar idle-kills
  only with zero in-flight calls, and spawn cold starts are
  measured into the log.
- Credential-store failures surface at startup and in status
  instead of being swallowed until the first key read.

### Removed

- The Telegram surface (actions, payload type, settings schema);
  a legacy `telegram:` settings block still loads and drops on
  the next save.
- `openbutlerd executor`: the standalone executor binary owns
  the role; the daemon mode answers with the migration sentence.

### Fixed

- `connectedClients` in the status answer counts only the
  caller's visible connections.
- Session save failures reach the publish path (`session_save_error`)
  instead of a hardcoded `None`.
- Keys add/remove slot integrity: store read errors no longer
  shrink rosters, removals delete descending, and the file
  backend no longer re-acquires its own lock under merge.
- The remote `execute_command` gate consumes the origin's declared
  sandbox boundary; unbounded origins go to manual review.
- `machine_id` claiming is exclusive-create on daemon, executor
  and CLI alike, so concurrent first use cannot split an origin.

## [Unreleased]

## [0.2.2] - 2026-12-13

### Fixed

- Executor-door replies carry the negotiated wire version instead of
  the client door's stamp.
- Remote `execute_command` scope now walks the command text like the
  local hook (cd chain, path tokens, regex layers) instead of
  reading only the call's cwd, so a `cd` out of the workspace or a
  state path inside the text classifies as it would locally.
- Session save three-way merge no longer loses one side's appends
  from an empty baseline or duplicates an append both sides made.
- Settings load fails closed when the credential store cannot be
  read completely, instead of presenting legacy file values as
  configured keys; the file backend reads the already-loaded
  secrets instead of re-acquiring the transaction lock.
- Operator stop markers propagate write failures instead of being
  dropped, so the health pass cannot undo an unrecorded stop.
- Silent failure drops removed: denial recording, ledger opening,
  legacy session import and HTTP dispatch panics are logged.

### Changed

- Shell resolution delegates to the protocol kernel (one flag table,
  one auto walk); the MXC command-line builder refuses double-quoted
  parts instead of stripping quotes and altering the command.
- Dead execution surface removed (`JobState`/`JobEvent`,
  `ToolBackend::classify`/`requires_origin`); `agent_computer_on`
  caches on the settings file fingerprint.

## [0.1.2] - 2026-12-11

### Added

- The Contributor License Agreement (`CLA.md`) and its CLA Assistant
  workflow (`.github/workflows/cla.yml`): a first-time contributor signs by
  pull-request comment, the signature is stored in
  `signatures/version1/cla.json`, and the existing per-commit DCO sign-off
  continues to apply alongside it.

- Backup lifecycle: snapshots are named (`<YYYYMMDD-HHMMSS>-<4hex>`),
  built in staging and atomically renamed with a `manifest.json`,
  listed/deleted/restored by id, and pruned to the newest
  `daemon.backupKeep` (default 10) after every create. Restore is
  supervised: the host verifies the snapshot, swaps the data
  directory and sandbox trees with the previous state kept beside
  it, and the control plane brings the host back on the restored
  state. `settings.set-backup-schedule` turns on automatic
  time-based snapshots through the same path.
## [0.2.1] - 2026-12-12

### Fixed

- Executor-door admission: the first-frame classifier now checks
  against the version negotiated for the door instead of the
  client door version, so a v3 executor's auth frame is admitted
  (0.2.0 refused it with the first-frame sentence).

## [0.2.0] - 2026-12-12

### Changed

- Executor door v3: the origin executor is now a tool-independent
  runner bridge living in the openbutler-executor repository. It
  runs one daemon-sent command under its OS-native sandbox and
  streams the output back; tool translation, gating and result
  shaping happen daemon-side. `openbutlerd executor` retires to a
  migration sentence, and the daemon release no longer assembles
  an executor asset. Executors on the previous door version are
  refused at hello with the update sentence.

## [0.1.3] - 2026-12-12

### Added

- Executor packaging: `openbutler-executor` ships as its own binary
  in every bundle and as its own release asset, sharing the entrypoint
  `openbutlerd executor` keeps. Client installers provision it into
  the shared bin directory (absent installs, older updates, never a
  downgrade) and the binary registers its own sign-in entry on first
  start under the standard layout.
- `executor.hello` negotiation: an executor declares its protocol
  range and capabilities first; the daemon picks the highest common
  version and every later frame is stamped with it. Legacy executors
  that open with auth at version 2 keep working unchanged; disjoint
  ranges refuse with a sentence naming the update command.
- `executor.origins` lists this account's enrolled origin machines
  (label, platform, live flag); enrollments persist the machine's
  self-described label and platform at claim time, and missing-origin
  tool failures carry a remediation install command beside the pinned
  sentence, which does not change.
- Executor self-update: `openbutler executor update` fetches the
  checksum-verified executor asset, verifies `SHA256SUMS`, refuses while jobs
  are running, swaps with rollback, and restarts the serve.

### Fixed

- The darwin workflow's publish step is idempotent per tag: re-dispatching
  it replaces the darwin lines in `SHA256SUMS` instead of appending a
  second hash for the same archive. The duplicate line made `install.sh`
  and the self-updater reject the correct macOS archive.

## [0.1.1] - 2026-12-11

### Added

- `settings.set-agent-computer` ({op}): the agent computer - the
  per-account docker containers - is now a runtime feature the admin
  opens and closes from settings instead of an install-time shape.
  Enable requires docker answering live, persists
  `daemon.agentSandbox`, provisions every account's container, and
  answers per-account results; disable persists off first, then stops
  every container; remove stops and deletes every container with all
  sandbox data. Absent setting means off. While the feature is on,
  account add/disable/enable/remove refuse before mutating when docker
  or the control plane cannot answer, boot heals missing containers,
  and an upgrade with existing sandbox trees persists the feature on
  once. `status` reports the computed state.
- Refused control-plane sandbox operations land in the audit chain as
  `audit.sandbox_lifecycle` failures carrying the refusal sentence;
  previously only successes were audited on that door.

### Changed

- The install-shape marker is retired: installs are identical, docker
  is probed live where an operation needs it (never at install), and
  a leftover `install-shape` file is ignored. The OS-native boundary
  is resolved by the spawner's own cached probe (with MXC proving
  itself by a real container run on Windows) instead of a recorded
  daemon-side fact.
- The control plane binds loopback only (127.0.0.1:8318), per the
  spec's machine-local decision; it previously bound all interfaces.

## [0.1.0] - 2026-12-10

### Added

- The origin executor ships: `openbutler executor start | status | stop`
  runs a background serve on the machine that holds the workspace, dials
  the daemon outbound (local pipe or the registered remote target),
  authenticates with the stored device session, subscribes as the
  workspace's origin, and runs offered shell jobs through the local tool
  path - native wrap, process group, self-protected refusals, bounded
  output frames, cancel kills the tree, and one terminal `job.result`
  per job. An e2e test drives the shipped binary with a scripted fake
  daemon.

### Changed

- The default data directory is now named for the binary:
  `%LOCALAPPDATA%\openbutlerd` on Windows (and the matching
  `openbutlerd` directory on macOS and Linux), instead of
  `openbutler-daemon`. `OPENBUTLER_DATA_DIR` still wins when set.
- The license moves from MIT to the Apache License, Version 2.0: `LICENSE`
  carries the canonical text, `NOTICE` names the copyright, and the
  workspace, the sidecar package and the README now declare
  `Apache-2.0`. Contributions are signed off under the Developer
  Certificate of Origin (see `CONTRIBUTING.md`), and the OpenButler name
  is governed by `TRADEMARK.md`.
- Provider keys leave the filesystem: every `keys.add` / `keys.remove`
  and the turn's secret read now go through one `KeyStore` trait whose
  default backend is the platform credential store (Windows Credential
  Manager, macOS Keychain, Linux Secret Service), with the legacy
  `config.yaml` document kept as the migration source and as the
  `OPENBUTLER_KEYS_BACKEND=file` escape hatch. A one-time boot-time
  import moves every provider slot, verifies it by reading it back, and
  only then drops the file copy - a failure keeps the file side intact
  and the next boot retries, and the audit chain records the account
  names, never the values.

- The team feature and the Modal credential pair are removed from the
  product end to end: the `team` settings block, the team prompt block
  and the team module are gone, and a legacy document carrying a team
  block or a team ticket still parses while the value is dropped (the
  removed-key rule).

- `daemon.install` / `daemon.uninstall` are renamed to `daemon.enable`
  / `daemon.disable`: `install` reads as "fetch and set up the program",
  while this pair only writes or removes the sign-in entry. The verbs
  now match the service manager vocabulary the rest of the family
  already speaks (`start`, `stop`, `restart`, `status`), the audit
  target follows the action, and no alias carries the old names.

### Added

- The remote executor contract (faz 8a): the `job.*` wire frames
  (`executor.subscribe`, `job.classify`, `job.offer`, `job.output`,
  `job.result`, `job.cancel`) in `openbutler-protocol`, the workspace
  record's `origin` stamp, the in-memory origin registry behind the
  WebSocket door, and the router that sends a client call to a
  subscribed origin's pump - classify folded into the gate, one offer,
  streamed output, the terminal result, and the pinned
  missing-origin sentence. The origin-side runner and reconnect /
  resume land with the remaining faz 8 items (see
  `docs/superpowers/specs/2026-12-09-remote-client-executor-design.md`).

- The outside whitelist (`trustedPaths`, written through
  `settings.set-trusted-paths`): a shell call whose every outside
  target sits on the list skips the prompt. The exception list never
  carries the boundary - state still refuses, unlisted paths still
  ask, and the empty list is the default behaviour.

- The informed root choice: an attach whose root is a whole drive or
  the user's home folder carries the spec's warning sentence until the
  owner stamps `workspace.acknowledge-root` (once per root,
  owner-scoped, idempotent, audited). The warning informs and never
  blocks - the session attaches either way.

- The plain install now runs its tools inside a real boundary: bwrap on
  Linux, Seatbelt on macOS, MXC Execution Containers on Windows 11 24H2+
  (verified on this machine: processcontainer). The installers detect the
  shape once (`--native` / `-Shape` only override), record it in
  `install-shape`, and every runtime decision reads that marker - a
  native or approval install never offers the `container` host and never
  probes docker at call time. Without any backend the install stays
  approval-gated and says so in its label.

- The docker install shape and the account''s agent container: one
  container per account mounting only that account''s
  `sandbox/<account>/` tree, built through a `sandbox` action the
  control plane answers behind the `host.manage` capability. The
  docker socket lives only in the control plane; the daemon reaches
  it over a loopback WebSocket with the peer address as identity, and
  every payload is validated fail-closed before any engine call
  (privileged refused, state never mounted, network off unless a
  domain allowlist is configured, exec argv bounded). A tool call on
  a `container` workspace runs `execute_command` as an exec inside
  the account''s container; other tools keep their local
  implementation over the shared mount, and a host without an engine
  answers the fixed unavailable sentence.

- `whoami` answers who the acting connection is: the account and its
  role on a remote door, the machine identity on the pipe, the door
  itself, and the keys that connection holds - the host composes the
  line, the client renders it. Pre-attach and behind the `self` key.

- The `attach` answer carries the session's workspace view (`workspace:
  {id, host, kind, root}`) and stamps `meta.workspaceId` on the
  snapshot: one record per (owner, root), created on first attachment,
  with the fallback root labelled `scratch` and existing owned sessions
  backfilled once behind the `workspaces_migrated` guard. Every tool
  call takes an optional `host` parameter (`client` or `container`)
  defaulting to that workspace's host; the only override direction is
  toward `container`, and a container host without a backend refuses
  before running.

- The application's own data is closed to tools: the self-protected
  state set, computed at runtime from the data directory, is refused
  on every file path, shell argument and cwd. No root may overlap it
  (choosing it as a workspace answers the refusal), the classifier
  answers it ahead of every root and no approval mode can reach it,
  listings and search drop its sessions, and the shell spawn refuses
  its working directory. Canonicalize-then-compare is the
  transitional baseline, not a boundary; handle-based verification is
  the closure criterion.

### Removed

- `admin.create` is gone: account creation is one surface. `user.add`
  creates accounts under a role, and on an empty host its first row
  becomes the admin whatever role the payload asks for — the bootstrap
  rule `create` enforces. The no-account message points at
  `openbutler user add`.

### Changed

- The HTTP action door now carries a refusal's class in the status code
  instead of answering every failure with `200`: `403` for permission
  and scope refusals, `429` for the connection's pace, `404` for a
  missing target, `409` for a conflict, `400` for anything else the
  dispatch refuses. The envelope itself is unchanged and the framed
  door is unaffected, so `curl -f`, proxies and monitors see the
  failure the body already carried.
- The status screen now answers with host, state, session and attached
  clients rows composed from the facts each side owns: the daemon
  states its program and doors, the connection states its identity, and
  the attached list shows only what each client stated about itself
  (the optional `clientName`/`clientVersion` request payload). The
  capabilities and version-skew rows left the composed screen; the JSON
  fields (`capabilities`, `notifications`, and the new `clients` array)
  stay.
- The machine's removal moved to the control plane: `daemon.uninstall`
  is served by the supervisor, which removes the login entry and then
  takes itself down - the host's dispatch only points at the new door.
  The plane's loopback peer is the machine's own identity (the same
  trust the host pipe carries), so a local removal needs no session.
- The session-scope authority is now the `sessions.any` capability key,
  never the role's name: the admin bundle carries the key (seeded from
  the catalog, so a new key cannot leave it behind), the member bundle
  does not, and the host pipe answers by identity as before. One role
  name no longer grants anything by itself.

### Added

- `auth.logout` signs the acting connection out: the host revokes the
  device session behind its token in the same call and answers with its
  own sentence. The action is remote, pre-attach, and sits behind the
  `self` key, which every role now holds - a member can always sign out
  of its own sessions.
- `device.list` and `device.revoke` manage this account's own device
  sessions: the list renders only the asking account's rows (the current
  one marked) and the revoke deletes one id the store proves the account
  owns - the stolen-token recovery a user runs from any device they
  still hold. Both are remote, pre-attach, behind the `self` key, and
  both refuse on the host pipe (the machine identity signs in nowhere);
  a foreign id hears the house refusal, an unknown id its own sentence.

### Fixed

- The per-account device-session cap now counts that account's own live
  sessions instead of the whole table: ten sessions across other
  accounts no longer lock every new sign-in out of the host.
- The host pipe's status screen now reports every capability key the
  machine identity holds: the pipe skips the gate by identity, and its
  connection state now carries the same full key set the screen renders,
  so a local `status` no longer shows an empty list.

- `attach` now carries the same session scope `session.list` applies:
  a member's answer contains only the rows it owns in `savedSessions`.
- A schedule attachment is refused for a connection that does not own
  the schedule's persistent session, the rule the chat path already
  applied — a member can no longer open another account's schedule
  conversation by id.
- The login door caps its own body at 16 KiB and refuses on length
  before any JSON is parsed, instead of letting the unauthenticated
  endpoint parse the router's full frame cap.
- The data and log directories are created private (`0700`) on POSIX
  and an existing host tightens in place; log files land with `0600`,
  so a socket or a log never sits in another user's reach while its
  permissions catch up.
- The first named-pipe instance claims the endpoint exclusively, so a
  name held by another process fails the server closed instead of
  sharing clients with it.
- `default_inbox_path` never answers with a path outside the team
  inbox, whatever segments a team key carries.
- Every password write path enforces the sign-in ceiling: `create`,
  `user.add` and the password change now refuse anything past the
  protocol cap, so an account can no longer be created with a password
  sign-in would reject.
- `remove` and `disable` take their admin count inside the same write
  transaction as the change, so concurrent admin operations serialize
  and the last enabled admin survives; `disable` performs its account
  update and session revocation in one transaction.
- Session verification reads the account's state: a disabled account's
  token stops verifying even when its session row survived a partial
  disable.
- `execute_command` scope resolves every path token the way a shell
  groups it: an embedded `..`, a variable prefix (`$PWD`, `%CD%`) or a
  bare parent reference no longer reads as inside the workspace, and
  an unknown variable fails closed.
- Sign-in throttling is per identity: five wrong passwords shut only
  that account's door, a successful sign-in clears only the signer's
  own failure count, and the concurrency count is released slot by
  slot instead of wholesale.
- `revoke` answers for the session it was asked about: pruning expired
  rows beside a miss no longer reads as a revoked session.

### Fixed

- The capability gate now holds on the host pipe: every connection runs
  only the actions its keys carry, the machine identity holds the new
  `MACHINE_ADMIN` set (maintenance, configuration, credentials, reads and
  identity - never the session or notification surface), agent work
  refuses with the sign-in sentence, and the loopback control plane
  carries the local admin set the way the pipe does.
- The status screen names the sessionless pipe connection `local admin`
  and reads a signed-in pipe connection's account the way `whoami` does,
  instead of hardcoding "machine identity" regardless of the session.
- A repeat sign-in from a device that still holds a live session is
  refused with `ALREADY_SIGNED_IN` (one session per device; a different
  device still signs in, a sign-out frees the device), and the sign-in
  commands print the host's composed `whoami` line instead of pasting
  the status screen.
- An approval timeout records its own `timeout` verdict in the actions
  ledger (schema v12 rebuilds the table's CHECK), and a run without a
  terminal sends no approval answer at all - the host's timeout settles
  the call instead of a fabricated deny.
- With nothing configured the host binds its pinned local door
  `127.0.0.1:8317`; `--no-listen` still refuses it for one run.

## [0.0.24] - 2026-12-05

### Fixed

- An operator's `stop` now sticks: the stop records its intent and the
  health pass leaves a marked stop alone, so the plane no longer brings
  the host back five seconds after it was asked to shut down. The
  control plane's own stop records the intent the same way - both doors,
  one rule. Any start clears the mark - deciding to run again
  supersedes deciding to stay down - and a crash (no mark) is still
  recovered.

## [0.0.23] - 2026-12-05

### Fixed

- The control plane's health pass keeps a host alive: it probes every
  few seconds and starts the host when nothing answers, so a boot with
  nobody home (or a host that crashed) ends with a serving host. The
  deploy scripts used to supply the first start by hand - a reboot
  found the plane listening and the door shut.

## [0.0.22] - 2026-12-04

### Fixed

- The replacement host now takes the start lock in handover mode: an
  update swap or a warm restart arrives while the previous host is
  still leaving the lock, and the contender waits out that shutdown
  instead of refusing with "already running" - which aborted the swap
  and rolled the update back. A normal start still refuses at once: the
  mode is asked for only by the spawn that replaces a live host.

## [0.0.21] - 2026-12-04

### Fixed

- The control plane now speaks the host's own transport: WebSocket,
  admitted by the same first-frame rules and carrying the same
  newline-framed JSON the client dials. The plane was answering raw TCP
  while every client dials `ws://`, so the fallback door `restart` fell
  back to was unreachable - proven live by a round-trip test that
  handshakes, logs in through the admission gate and asks for `status`
  over real sockets.

## [0.0.20] - 2026-12-04

### Added

- `openbutlerd supervise`: the control plane - a separate process from
  the host that outlives every stop and answers `status` and `stop`
  (with `restart: true` for stop-then-start) behind the same auth plane
  and the host's own `host.manage` capability key. Both names are
  declared in the protocol catalog, so the client's own declaration gate
  lets them through. Boot entries register `supervise` now, and an entry
  an older build wrote is rewritten on the next boot without any manual
  step.

### Fixed

- The synchronized `daemon update` no longer re-downloads a bundle a
  previous pass already staged: the manifest, the local digest, the
  release's SHA256SUMS and the extracted build must all agree, then the
  check skips the retrieval entirely. The staged path now points at the
  extracted build itself - the swap installs that file, never the
  archive bytes.
- Sign-ins on the control plane land on the audit chain (`audit.login`,
  success and refusal) exactly as they do on the host's door; a broken
  settings store no longer takes the door down with it; a replaced host
  is reaped instead of lingering as a zombie behind the long-lived
  supervisor.
- The default ports move into the protocol crate as one source of truth
  (`DEFAULT_LISTEN_PORT`, `DEFAULT_CONTROL_PLANE_PORT`) - the digits
  exist once, pinned by one test.

## [0.0.19] - 2026-12-04

### Fixed

- The staged host binary now carries the execute bit, so `daemon update`
  starts the replacement build instead of failing with EPERM on unix.

## [0.0.18] - 2026-12-04

### Fixed

- The login entry now records the host with its `run` argument, so the
  supervisor starts a serving host instead of a binary that prints a banner
  and exits.

## [0.0.17] - 2026-12-04

### Added

- Every host provisions its own supervisor on first boot: a standard
  install registers start-at-sign-in idempotently (Run key, systemd
  user unit, launchd) with no operator command, a custom
  `OPENBUTLER_DATA_DIR` layout is never touched, and a registration
  failure is reported instead of failing the boot.
- A restart stop brings its own replacement: the arm spawns this same
  binary before the ack - only the daemon's own binary is relaunched,
  anything else refuses with a sentence and nothing shuts down - and the
  child waits on the start lock until this host's graceful exit releases
  it.
- `logs.query` and `audit.query` answer newest first and accept an
  optional `order` (`oldest` walks the window chronologically); any
  other word is refused with `order must be newest or oldest.`

### Changed

- `status` advice is the host's own: when the client's declared actions
  and the host's catalog differ, the daemon composes a human sentence
  (update this client / update the host / update both) from the two
  catalogs, with the versions picking the direction. A matching catalog
  says nothing even when the version numbers differ.
- `stop` is a capability-gated wire action now (protocol exposure moved
  to Remote in b328994): locality never decides - an admin stops or
  restarts the host from anywhere, a member is refused by the ordinary
  capability gate, and the local-only sentence list loses its stop entry.

### Fixed

- The update audit tells the truth about what happened: only a real
  swap records `audit.update_applied` (its code is the installed
  version); a check that changed nothing records `audit.update_checked`
  with its outcome (`up_to_date`, `disabled`, `available <version>`, or
  the skip's reason verbatim), and a refusal before the check is a
  failed check instead of a failed apply.
- One child death logs one `sidecar.exited`: the kill path and the
  stream's EOF watcher both observed the same exit, and the second one
  recorded it again; the first observer logs, `last_exit` still serves
  diagnosis either way.

## [0.0.16] - 2026-12-03

### Fixed

- The release-index check asked GitHub for a doubled path
  (`.../releases/latest/releases/latest`) and answered HTTP 404: the
  index constant is the root again, one composer serves both callers,
  and a pin composes the production constant to the canonical index
  URL.

## [0.0.15] - 2026-12-03

### Fixed

- The version skew line is information, not a command: the status screen
  prints `daemon <build> / client <build>` in plain tone (no "update your
  client" from semver arithmetic alone - the catalog decides
  compatibility, and the client names unfamiliar actions itself).
- The update check against the real release index: requests now carry a
  `User-Agent` (GitHub's API answers 403 to one that is missing -
  measured), and the retrieval switch short-circuits before any dial, so
  `daemon update` with `updateEnabled: false` answers "Update retrieval is
  off." without touching the network. The loopback test server now
  enforces the same User-Agent rule, and the disabled path is pinned by
  an unreachable endpoint (a dial would surface as connection refused).

## [0.0.14] - 2026-12-03

### Added

- The status screen carries the acting account's keys (`capabilities: ...`)
  and the version skew the host computes from its own build against the
  `clientVersion` the client states - one sentence for every client
  (`daemon 0.0.13 / client 0.0.12 - update your client.`), pinned at the
  wire for current, older and versionless clients.

- `daemon.update` at the dispatch surface: the synchronized check
  (`check_once` on demand), the staged swap applied to the running host
  (`apply` keeps the previous build as `.old` and holds the replacement
  at the start lock until this host exits), the busy-turn refusal and the
  operator sentences for every outcome - pinned by unit tests for the
  sentences and both swap paths, and by the CLI wire call.

### Fixed

- `daemon update` keeps its sentence on the wire: the arm now flags
  `shutdown_after_response` instead of requesting the stop inline, so the
  connection writes the ack before this host exits (the stop arm's rule).
- The applied update is smoked: a replacement that dies within the first
  moments (a boot crash) is rolled back to the previous build
  automatically - `apply` hands the child to `verify_replacement`, which
  restores `.old` and reports the failure; no manual recovery, ever.
- The `pinsync` CI job: the CLI's protocol pin may never trail this
  daemon's (the 2026-12-02 `config update` incident — the daemon
  supported an action its client's frozen catalog refused). The job
  fetches the other repo's pin and fails on drift, in both directions.

## [0.0.13] - 2026-12-02

### Added

- The user accounts in `openbutler.db` (`users` + `role_capabilities`, schema 4 → 5):
  identity moves from `admin.json` to rows with roles as data, and the legacy
  account imports exactly once with its argon2id verifier untouched — the same
  password signs in after the migration (production-shape test pinned).
- Capability seeds: admin holds every declared key (generated from the
  protocol catalog), member the approved five; a pin test keeps the two in
  step with `Capability::ALL`.
- `session_owners`: `session.new` stamps the owning `usr-` id when a
  signed-in connection creates a chat; pipe-created chats stay unowned
  (fail-closed for the member scoping the gate slice adds).
- Device sessions carry `user_id`: minted per verified account, backfilled
  for pre-account rows to the single admin, and the dispatch state exposes
  the account beside the session.
- Audit records carry the acting account (`user`) behind the actor — absent
  on the pipe and on old records, with old-chain hash compatibility pinned —
  and the evidence fields moved from positional arguments to an `Evidence`
  bundle.
- The capability gate on dispatch: a remote connection runs only the
  actions its role carries the key for (deny by default; an empty key set
  denies everything), the host pipe keeps the machine's own authority, and
  every refusal lands in the audit chain as `audit.refused` with the
  account and the key that was missing.
- The account management surface: `user.list` (the directory without
  verifiers) and `user.add`/`remove`/`disable`/`enable` over the wire,
  pre-attach and behind `users.manage`; every store decision arrives as
  the host's own sentence, sessions are revoked on remove/disable, the
  last-admin and self-removal rules are pinned at store and wire level,
  and the mutating arms record `audit.user_added`/`user_removed`/
  `user_disabled`/`user_enabled` naming the account that asked.
- Ownership scope on the session read surface: `session.list`,
  `session.search`, `session.load` and `attach` answer only what the
  acting account owns — `session_owners` rows stamped with its id, so a
  session nobody owns belongs to nobody (fail closed) — refused with
  `That session belongs to another account.`; an admin and the host pipe
  keep the whole machine. The member's search window is scoped before
  paging, so its `total` counts its own rows.
- The status answer carries the acting connection's capability keys
  (`capabilities`), so a client knows what to hide: an action its account
  may not run is not rendered at all (the Discord-style visibility rule),
  while the gate itself stays the authority.
- `about.report` carries `actions` - every catalogued action beside the
  capability key its role must hold - so third-party clients compute
  their whole surface from the wire and never hardcode a permission
  table (pinned against the protocol catalog).
- Patch update retrieval: a jittered check after boot and daily after
  that asks the release index, and a newer **patch** on the same line is
  downloaded, SHA-256-verified against `SHA256SUMS` and staged under
  `<data>/updates/<version>/` - nothing running ever changes, and the
  swap waits for `openbutler daemon update`. A minor/major release is
  news only (never fetched), a digest mismatch stages nothing, and the
  inbox announces each version once. The `updateEnabled` setting (on by
  default) switches retrieval off without a restart, and the admin flips
  it over the wire with `settings.set-update` (`{enabled}`) - saved
  through the settings pair, reloaded into the live copy, audited as
  `audit.settings_changed`.
- The data layer stands behind one boundary: `store/` holds every
  repository (sessions, schedules, notifications, review, catalog,
  users, device sessions, the search index, backup) and the ledger
  keeps the connection, schema and event log. A confinement test walks
  the source and fails on any SQL — or any connection open — outside
  those roots (the legacy `team` store keeps its own while it waits for
  its port decision). Feature modules orchestrate and hold the
  refusals; they never touch SQLite. `auth::users`/`auth::sessions`
  live as `store::users`/`store::device_sessions` behind the same
  public re-exports, and `indexing` re-exports from `store::index`.
- Session transcripts move into `openbutler.db` (`openbutler_sessions`,
  one row per position in `openbutler_session_entries`, schema 8 → 9):
  save writes meta, conversation and entry rows in one transaction
  behind the session's lock, reads take rows first (a legacy
  `sessions/<id>/<id>.json` document imports once on read and retires to
  `.migrated`, an unreadable one quarantines to `.corrupt` first), and
  the listing answers from rows - a legacy document is found and
  imported on the way, never read as the source of truth. The
  denormalised columns follow the `derive_meta` contract, so a header
  that says "draft" stays a draft even when its entries carry a user
  turn. `SaveOutcome::Written` carries the session id, and the read
  tool fingerprints the transcript document (live file bytes, the
  retired copy, or the serialized rows) instead of requiring a file.
- The catalog moves into `openbutler.db` (`openbutler_catalog`, schema
  7 → 8): one row per provider carries its normalized line and the index
  counts, every fetch replaces the table in one transaction beside the
  `catalog.fetched_at` freshness stamp (the staged rename's guarantee,
  kept), reads address a row instead of a byte range, and the store
  revision the memo and the derived view follow is `{fetchedAt}:{count}`
  from the rows. A legacy `catalog.ndjson` imports once on read with its
  header validated exactly as before and retires to
  `catalog.ndjson.migrated`; an unreadable header quarantines to
  `catalog.corrupt`. No catalog file is written anymore, and the
  sweep still retires the old layout's leftovers.
- The auto-review stores move into `openbutler.db` (`openbutler_denials`
  with the 50-cap keeping the newest, `openbutler_approvals` one-shot
  markers, schema 6 → 7): a recorded denial and an approval marker are
  rows in one transaction each, consume rolls back unless the store
  agrees (a failed commit still answers "no approval"), and a legacy
  `auto-review-denials.json` / `auto-review-approvals.json` imports once
  on read — a document that no longer parses still quarantines to
  `.corrupt` first, an imported one retires to `.migrated` with its bytes.
- The schedule store moves into `openbutler.db` (`openbutler_schedules`,
  schema 5 → 6): `load`/`save` read and replace rows in one transaction
  behind the host's store lock, a legacy `schedules.json` imports once on
  read (parsed with the byte-preserved messages) and retires to
  `schedules.json.migrated` with its bytes, and rows always win over a
  document that reappears — so deleting every schedule never resurrects
  the file.
- The database file is `openbutler.db` (was `state.db`): adopted once on
  the next open - the legacy file and its write-ahead companions are
  renamed in place, rows intact, and once the new name exists the legacy
  name is never touched again. One path names the file for every reader
  and writer.

### Removed

- The `projects.json` registry and its `session.select-project` action:
  the feature was never designed end to end, so the action left the
  protocol catalog (docs row and capability pin went with it), the
  dispatch arm and `state::projects` are gone, and the removal is pinned
  by the router's own unknown-action answer. `session.new`/`attach` keep
  their `projectId` shape checks (wire shape, no registry read), and the
  `SessionProject` record field stays for records that carry it.

### Fixed

- The search index reads the store, not the directory: the sync
  fingerprints `(updated_at_ms, entry bytes)` per stored session, a
  rows-only chat indexes like any other, a legacy document imports
  before the plan runs, and retiring that document no longer purges
  what was indexed (the stale rule is now "the store dropped it").
  The file-stream path is gone — `index_record` loads through the same
  read doors the rest of the daemon uses, and a record the read bound
  refuses is marked `(unreadable)` like any other.
- `sessions.prune` prunes rows: selection enumerates the store (a
  rows-era session may have no directory at all), the identity re-check
  re-reads the stored fingerprint, and apply removes the directory when
  one exists plus the transcript and ownership rows in the store.
- The capability refusal now reads `Permission denied.` — a short, neutral
  line with no implementation vocabulary; which action was refused and
  which key was missing stay in the audit record (`audit.refused`), the
  diagnostic channel, never in the sentence shown to the user.
- The provider refusal now reads as an action, not a mechanism: a session
  with no model configured points at the setup wizard, a configured one
  says this host cannot serve that provider — both sentences pinned.
- The workspace sidecar fallback resolved one directory too low
  (`crates/sidecar`), so a boot without the packaged layout - a local
  build, a test run - spawned nothing and every one-shot run ended at
  `MODULE_NOT_FOUND` behind "The background host did not start the
  one-shot run." The pinned test reaches the script that exists; a
  live run now reports the turn's own result instead. The packaged
  release layout (sidecar beside the binary) was always correct.

### Changed

- Sign-in verifies against `users` with the same messages, throttle and
  timing-oracle resistance; `auth::AdminAccount` is replaced by
  `auth::UserStore`. The protocol pin moves to `765d8b1` (capability keys
  and the audit user field).

## [0.0.12] - 2026-12-01

### Fixed

- The notifications table reaches existing databases: `SCHEMA_VERSION`
  moves to 4, so a `state.db` stamped by v0.0.10 (schema 3) runs the
  migration and gains the inbox table instead of short-circuiting on the
  stamp. Writes failed with `no such table: openbutler_notifications`
  while reads answered empty; a fail-before test replays that production
  shape.

## [0.0.11] - 2026-12-01

### Added

- A session-wide pace on the action gate: one shared bucket per actor
  across every connection it opens (100 burst, 30/s), so a flood of
  short-lived connections cannot reset the per-connection limit by
  reconnecting.
- Audit segments seal into a compressed archive: the active chain file
  seals at 8 MiB into `<data>/audit/archive/audit-<UTC>.jsonl.gz`, and
  the tail, the query and the verifier walk every file as one chain.
  Evidence is compacted, never deleted - retention stays bounded by
  compressed history, and a seal a crash left half-done finishes on the
  next append (flate2, pure-Rust backend).
- The notification inbox: one human-facing service the daemon owns —
  `notifications.emit` (validated, redacted, idempotent on `dedupeKey`,
  pushed live to every connection except the requester),
  `notifications.list` with the host-composed screen lines and unread
  count, `notifications.mark-read`, and the `notifications.unread`
  counter inside `status`. The operational log, the audit chain and this
  inbox stay three separate planes.

### Changed

- A stored-session presentation (`auth`) no longer writes an audit row.
  The chain grows on the credential sign-in and on denials - one row per
  connection would bury both.
- `admin.backup` answers over a remote connection: the snapshot belongs
  to the backend that holds the data, wherever that backend runs.

### Security

- The view-only gate answers for every action. It was conditioned on
  the binding partition, so a view-only session reached every mutating
  pre-attach action (`settings.setup`, `keys.add`, `admin.create`, …)
  while the legacy gate never partitioned it (daemon-host.ts L3497).
  The condition is now `read_only && !view_only` at the resolved
  action, pinned by a read-only connection that cannot reach a
  mutating pre-attach action.

## [0.0.10] - 2026-12-01

### Added

- The log system: a segmented ring writer (eight 32 MiB segments, 256 MiB
  total) emitting the protocol's 12-field event records, an additive event
  catalog, and `logs.query` / `logs.set-level` over any authenticated
  connection. Events now exist at the diagnosis gaps - door timeouts,
  sidecar lifecycle, provider stalls - the writer runs off the request path
  with a bounded queue, reports its drop count on `/metrics`, and flushes
  before exit.
- The audit system: an append-only, hash-chained `audit.jsonl` where every
  record commits to the previous hash, actor wiring from the admitted
  session, and `audit.query`. Login, admin creation, keys, permissions,
  settings, backup, autostart and prune actions write evidence, and
  exposure/view-only refusals are recorded too.
- Graceful drain on service-manager shutdown signals: SIGTERM and the
  Windows console-close events take the same shutdown path Ctrl+C already
  had.
- `daemon.install` and `daemon.uninstall` as local-only host actions: the
  daemon writes the login entry itself, so the machine's own files stay a
  host-machine concern instead of being written by a client.
- `admin.backup`, a local-only snapshot of the data directory (SQLite
  `VACUUM INTO` plus an integrity check; state and settings are copied,
  sockets, logs and the WAL are left out).
- A bearer-protected Prometheus exposition at `/metrics` (action counters,
  errors, sidecar restarts, uptime and resident memory).
- A per-connection token bucket on the action gate: 30 bursts, a 10-second
  recovery window, and a rate refusal sentence.
- macOS Tier-1: a launchd agent for `daemon install`, installer support for
  Darwin and fish profiles, darwin archives in CI and the release lane, and
  a declared support matrix in the README.
- The isolated and schedule `attach` variants behind the shared tail.
- `cargo-deny` (advisories, licenses, bans, sources) and coverage reporting
  in CI, plus `SECURITY.md`.

### Changed

- Binding keys compare in NFC, so an NFD macOS path spelling matches.
- The protocol dependency declares its version beside its revision, and
  `url` moves past RUSTSEC-2026-0592.

### Fixed

- Parallel tests no longer share one scratch data directory (a Linux-only
  ENOENT race where one test's cleanup removed another's directory).
- Sidecar resident-memory sampling uses `ps` on macOS, where `/proc` does
  not exist.

## [0.0.9] - 2026-11-29

### Fixed

- Device sessions now live in a transactional `state.db` table. Mint,
  verify/refresh and revoke serialize through SQLite, so a concurrent refresh
  cannot restore a revoked token and a failed legacy import cannot leave a
  partial store. Existing `sessions.json` files are imported once, with
  malformed or unsupported records failing closed.
- Remote admission now uses a 64 KiB typed frame, a JSON structure budget,
  bounded frame bursts and one deadline covering both frame receipt and
  credential verification. Invalid ids are not echoed and malformed session
  tokens never reach the store.
- Attach keeps a baseline per subscriber and buffers events until the
  response and snapshot are written, then flushes catch-up events in order.
  Queue and turn publishes share one sequencer, so a late or concurrent
  client cannot miss or reorder transcript updates.
- `session.search` now uses the shared payload validators: the query cap is
  500 UTF-8 bytes with matching wording, and paging accepts JS-integer number
  forms such as `8.0` while rejecting fractions and unsafe values.

## [0.0.8] - 2026-11-29

### Fixed

- An idle kill no longer leaves the door permanently dead. The child is a
  replaceable resource: after the ten-minute idle unload, or after a crash,
  the next call spawns a replacement under a spawn lock — ten waiting
  callers start one child, not ten — instead of sitting in the queue until
  the 2.5 s watchdog answers `QueueTimeout`. Every child carries a
  generation number so a task from an old process can never mark its
  successor dead, and calls still queued when a child goes are abandoned
  rather than sent to the replacement.
- A door error now names what happened to the call instead of an internal
  mechanism: "the call waited in the queue longer than allowed" — wrong on
  a dead door, where nothing was waiting for capacity — became "the host
  was already running its maximum number of model calls for the whole
  2.5s, so this call never started", and the rest say that the model
  process could not start (with the child's stderr tail), exited, accepted
  the call and sent nothing, or stopped mid-answer.
- A child that cannot start fails the call with its own reason: the newest
  8 KiB of the child's stderr and its exit status are kept (they were read
  and thrown away before), so a start failure carries `(stderr: …)` and
  `SidecarDoor::last_stderr` / `last_exit` expose the same evidence.

## [0.0.7] - 2026-11-28

### Removed

- The embedded web server. The daemon no longer serves a browser bundle,
  static files, a pairing link or a cookie-gated API, and it no longer
  refuses to start when `dist/client` is missing: it is a backend, so it
  runs with no client at all. `--web` and `--web-bind` are gone, `status`
  carries no web surface, and `web.report` left the contract. The remote
  door is now a WebSocket upgrade (`GET /ws`) that speaks the same framed
  protocol behind the admission gate, and the connection writer flushes
  every frame, because a socket write reaches the wire while a buffered
  transport does not.

### Added

- The HTTP API on the listener that also serves the WebSocket door, so a
  third-party client (Electron, a TV app, a script, curl) reaches the daemon
  without reimplementing the frame grammar. `POST /api/login` verifies the
  admin account and mints a session through the same store, lock and device
  rules the framed door uses; `POST /api/{action}` requires
  `Authorization: Bearer <token>` and carries the same request and response
  envelopes into the same dispatcher; `GET /api/actions` publishes the
  catalog. A request for an action the contract does not declare answers
  `404` with the catalog sentence, a local action is refused with the same
  sentence the socket door uses (the exposure gate runs once, in the
  dispatcher), and a streaming action answers `409` pointing at `/ws`
  instead of half an answer.
- The `session.search` action, the wire form of the derived index: a client
  sends keywords with paging, the host answers with the matching rows, the
  keywords it actually searched and dropped, and the screen it composed - so
  a client prints `lines` instead of rebuilding the table. No binding is
  required (the question covers every saved session) and the action sits on
  the view-only allow-list because it only reads.


- One schema authority for `state.db`: every table and index now lives in
  `ledger/schema.rs` with a `PRAGMA user_version` stamp and an ordered
  migration list, and `open_writable` is the only writable open — it sets the
  durable pragmas and completes an older file. The prune path and the event
  retry no longer open the database themselves (the retry was the one writer
  without a busy timeout, so it could fail with `SQLITE_BUSY` while the host
  was writing), and the usage DDL moved out of `usage.rs` into the same list.
  The twelve table and index names are identical to the previous build,
  verified against the old sources.
- The derived session search index and `session_search`: every transcript
  entry is chunked (1500-character pieces, a tool command and its output kept
  apart), stored in the same `state.db` as `index_sources` (a file's
  modification time and size), `index_chunks` and an FTS5 table. A sync reads
  only files whose `(mtime, size)` changed, a vanished file loses its rows,
  and an unreadable or oversized record is recorded once with no chunks so it
  is not re-parsed on every search. The query works in tiers and stops once a tier fills the page: the
caller's words as an exact phrase, then every keyword as a prefix under
AND, then any keyword as a prefix under OR. A keyword that appears in more
than a twentieth of the chunks (and in more than fifty of them) is dropped
before matching, because under OR it buries the rows that can tell anything
apart; the result names the keywords it searched and the ones it dropped.
Prefixes apply only to roots of four or more letters, at most two chunks of
one session come back, and a row that matches in several tiers appears once,
at its best tier. The hit carries the `session_read` display entry number,
the tier that produced it, and a `snippet()` window around the match.
Measured on a 651 MB corpus (197 sessions, 100 201 chunks): first sync
17-19 s, warm sync 17 ms, and the three queries that returned 13 472, 8 878
and 1 291 matches now return 34, 21 and 36 in 27-45 ms, with the right row
first.
- The session tools `session_list` and `session_read`: the picker query
  (newest first, `all` or the calling workspace, capped at 50) and a bounded
  transcript window (full id or unique prefix, `offset`/`around`, reasoning
  omitted, tool command and result projected, head-and-tail truncation,
  `nextOffset` to continue, and the sha256 of the whole record file).
- The file tools the model can call: `file_read` (paged text, directory
  listings, pattern mode), `file_write` (atomic replace with sha256 and diff
  stats), `file_edit` (one replacement, a batch, or an anchored line range),
  `glob` and `grep` (scans that skip `.git`, `node_modules` and symlinks).
  Every one passes the shared gate; auto-review proves the read-only three and
  escalates the writers, and `file_read` raises its inline budget because it
  pages its own output.
- A review in flight dies with the abort: stopping a turn drops the pending
  reviewer call and cancels its route instead of waiting out the budget.

- Every review call gets its own id, so a step review and a single-call review
  in one turn can no longer share a route.

- One review per step: the calls a step carries are judged in a single
  request, so the reviewer reads the step as one intent and the host pays for
  one decision instead of one per call; a step with a single reviewable call
  keeps the cheaper one-call prompt. A partial list, a duplicate index, or an
  index outside the step escalates the whole answer. On OpenAI-compatible
  endpoints the provider request carries the shape in the prompt (the SDK
  falls back to `json_object` there), so the strict parse on the host side is
  what enforces it.

- A verdict cache for the reviewer: an identical tool call in the same
  workspace reuses the decision it already got, so a step that repeats the
  same command is reviewed once. Escalations are never cached - a call that
  needed a human keeps needing one - and every verdict expires, so a stale
  decision cannot outlive the context it was made in.

- Denials and the one-shot approval that lifts one (`auto_review/approvals.rs`):
  a denial is remembered by a fingerprint of the call — tool, canonical input,
  workspace — so the same command in the same place is recognised when it comes
  back; `auto_review.approve` lists them numbered and marks one approved, and
  the gate consumes that marker before asking the reviewer again. A file that
  stops parsing is moved aside, never trusted half-read.

- An end-to-end pin for the reviewer: a mock provider answers the structured
  request with a decision, and the test asserts the request carried the
  schema, the tool result says `denied`, no `completed` result exists, and the
  denial sentence reached the transcript. The mock learned to answer a
  `response_format` request with one JSON body instead of a stream.

- The reviewer call path. When the prover cannot vouch for a call, the turn
  asks the reviewer: one `review` call over the door with the decision schema,
  the effect flags the host derived and a labelled transcript tail; the
  `object` answer is parsed and put through the coherence rules. An allow runs
  the call, a deny becomes `AutoReviewDenied` with the model's sentence, and
  everything else (no reviewer, a dead door, a timeout, an incoherent answer)
  asks the owner. The review rides the turn's own provider because that key is
  already in hand.

- `auto_review/request.rs`: the review call's one authority. The `SidecarCall`
  it builds is always a `review` with the decision schema and the policy
  system prompt, no tools and no provider options — so the call path, when it
  is wired, cannot assemble a review that differs from what the contract
  pins.

- The reviewer's contract: `auto_review/prompt.rs` carries the decision
  schema, the policy procedure and the authority/risk/confidence tables
  (verbatim from the source), plus effect flags derived against each field's
  neutral value so a missing or unknown value reads as a flag, never as
  quiet. `auto_review/decision.rs` parses an answer the way the schema would
  have allowed it and applies the coherence rules: an allow that rests on a
  non-granting authority, an unbounded risk, a guess, or a transcript gap is
  downgraded to an escalation. The call path is still to come — the gate's
  prover runs alone until then.

- The sidecar door's `review` call kind: one schema-constrained decision
  (`generateObject`) whose answer arrives as an `object` event, plus the
  decoder and router support for it. Ordinary calls stay byte-identical — the
  `kind` key is absent for them — so an older sidecar reads new commands as
  before. The auto-review judge lands on this next.

- `auto_review`: the deterministic half of the `auto-review` permission mode.
  A policy engine (`auto_review/policy.rs`) proves a call read-only — a bare
  program from a short list, no shell metacharacters, no writing flag — and
  the gate runs only those unattended; everything else asks the owner with
  the source's `manual-review` reason. The mode can only ever be stricter
  than `workspace`, never wider.

- `catalog.listToolModels`: the `--list-models` answer, composed on the host.
  It walks the configured providers, keeps the models the catalog marks
  `tool_call: true` (an absent flag counts only for a settings-only provider
  that carries a package, the source's `toolCallMode` rule), then applies the
  substring filter, the 200-row default and the narrowing sentence. The
  source's help line promised tool-capable models while its table listed
  every catalog model; the promise is kept here.

- Text continuations carry the stream they belong to (`text` | `reasoning`).
  The patch builder labels each delta from the entry it grows, so a client
  applies the label instead of inferring one from the index; ordinary text
  keeps its old wire shape and an older host reads as text.

- `catalog.listProviders` and `catalog.listModels`: read-only picker actions
  over the host catalog (id, name, model count, package; then the models with
  their declared limits). They answer before an attachment and say
  `loaded: false` instead of an empty list when no catalog is in hand.

- `settings.setup`, `keys.add` and `keys.remove` accept a signed-in remote
  session. The admin account is the trust boundary, so a remote admin can
  configure the host it owns; `admin.create`, `logs.tail`, `mcp.manage` add
  and `sessions.prune` stay local-only.
- Component installers (`install.sh`, `install.ps1`): select the release for
  the platform, verify it against `SHA256SUMS`, unpack into
  `~/.openbutler/bin` (`%USERPROFILE%\.openbutler\bin`), run the installed
  binary to confirm it reports the requested version, and write a marker so a
  second run is a no-op. `--version`, `--prefix`, `--no-modify-path` and
  `--quiet` are supported; `--prefix` lets the new stack live beside a legacy
  install until the user is ready to switch.
- A release workflow: one tag publishes three platform archives
  (`openbutlerd-<version>-<target>`) carrying the daemon, the bundled sidecar
  (`sidecar/dist/`, esbuild output, no `node_modules`) and the pinned Node
  runtime (24.22.3), plus a `SHA256SUMS` file. The tag must equal the
  workspace version or the build fails.
- The daemon resolves its Node runtime in one order: `OPENBUTLER_NODE`, then
  the runtime shipped beside the binary (`<exe dir>/node/node[.exe]`), then
  `PATH`. Before this, a packaged host ignored the runtime it shipped with and
  used whatever `node` the machine happened to have first.
- The admin account: one username and one argon2id verifier in `admin.json`
  (a PHC string, so its salt and cost travel with the record and a later cost
  raise does not lock anyone out). Created on the host machine only, by
  `admin.create`; a second create is refused and a broken store admits nobody.
- Device sessions: `login` answers with `LoginSuccess { deviceId, token,
  expiresAt }`, and every later connection presents that token as `auth`. The
  store keeps salted SHA-256 only, expires after thirty days, refreshes
  `lastSeenAt` at most once an hour, and refuses an eleventh device instead of
  evicting one.
- The sign-in lock: five consecutive failures hold the door for sixty seconds,
  shared by every connection, and a success clears it.
- The remote door refuses to open without an account: the host keeps running
  locally, records `host.listen_refused`, and never binds a port whose first
  frame could create the account.
- `admin.create` answers with the host's own sentence, so the client prints a
  line it did not compose.

- The AI gateway provider is supported. `@ai-sdk/gateway` was missing from
  the sidecar registry while the catalog marks a provider with it (id
  `test-provider`), so configuring one produced `unknown provider`. The package
  is a direct dependency pinned to 4.0.146, the version `ai@7.0.173`
  already resolves, and the handshake now reports twelve keys.

- A host started with `--web` now publishes the browser surface it serves:
  `status` carries `web.bind` and `web.pairUrl`, and `web.report` answers
  with them. Before, the publish call existed but nothing in the boot path
  made it, so the surface was never reported. `start_lock::host_status`
  exposes the raw status answer.
- `settings.setup.review` composes the wizard's Review block (`{lines}`)
  from the exact payload `settings.setup` takes, through one shared parse:
  the empty-set sentence, one bullet per provider with the default marker
  and its key count, and the default-model row. A review writes nothing.
- `mcp.manage` lists, adds and removes global MCP servers: the list
  screen is the host's (section, table or the source's empty sentence, and
  the management hint), `add` validates through the settings loader's own
  `parse_mcp_server_state` and refuses unseen-id collisions with the
  source's sentence, `remove` refuses an unknown id. Writes go through the
  settings pair save and reload the live copy.
- Structured logging: `logging` writes one JSON record per line to
  `<data>/logs/openbutler.log`, redacting credential-shaped keys and values
  and rotating at 5 MiB with three kept files (the source's `logging.ts`
  defaults). Boot writes `host.started`, the remote listener its
  `host.log` line, and every exit `host.stopped`.
- `logs.tail` defaults to that file, filters parsed records by `level` and
  exact `event`, and `format: "json"` returns the raw records.
- `sessions.prune` — the source's retention pass over saved sessions
  (`cli-main.ts` L1465-1526, `retention.ts`, `session-store.ts`), run
  inside the host because the host owns the files: a strict
  modification-time cutoff, the machine custodian never selected, rows
  `  <UTC date>  <id>  <bytes>`, a preview that deletes nothing, and an
  apply that re-reads path/mtime/size before removing the record's own
  directory. Each answer line carries the host's tone
  (`plain`/`info`/`success`/`warn`) so the client only applies its glyph
  palette. `Invalid duration "…"` (the shared retention parser) and
  `apply must be a boolean.` are the refusals; the action is local-only
  (`Session files are pruned on the host machine only.`), preserving the
  source's authority envelope. Deletion is a hard delete like the
  source's `rmSync` — pruning exists to reclaim disk, so routing the
  tree through the platform trash would keep the bytes.
- `keys.list` / `keys.add` / `keys.remove` — the provider key store
  (`cli/keys.ts`): rows carry `…tail` display fragments only; writes trim,
  drop empties, skip duplicates, create the entry enabled and keep
  `providerOrder`; remove clears the keys and keeps the entry. The write
  goes through the secrets document, so `settings.yaml` never carries a
  key. MCP-server and unknown-provider refusals are the source's
  sentences; the writes are local-only (`API keys are managed on the host
  machine only.` — a new credential gate). Pins: the empty row set, the
  append/dedupe path, the remove-keeps-entry path, both classification
  refusals, the keys payload shape, the remote gate and the
  settings/config split.
- `skills.list` — Agent Skill discovery, the `skills.ts` port: the seven
  roots in source order, frontmatter metadata (name must match the
  directory, description 1..=1024 chars, first 8 KiB, symlinks refused),
  dedupe with later roots winning, 128 per scope, ordered builtin →
  workspace → global then by name; the workspace is `<data>/custodian`
  unless one is named, and an explicit path canonicalizes. Pins: the
  scope ordering, the duplicate override, mismatched names, description
  bounds, an unclosed frontmatter block, invalid directory names, the
  action's roots/default, and an explicit workspace scanned end to end.

- `openbutler about` — the source's `runAbout` screen from the host's
  `about.report`: this CLI's version, the host's version and pid, the
  resolved command shell (the same authority the `execute_command` tool
  uses), the os/arch triple, the two configuration paths (names only) and
  the bundled sidecar. One added row: `Host`, because this build has two
  binaries and the source ran one process.
- `usage.report` — the usage screen's whole state, computed by the host:
  optional `{days, session, model}` in (`days` defaults to 30 and must be a
  whole number in 1..=3650 — `days must be a whole number between 1 and
  3650.`; the filters are optional non-empty strings under 512 bytes) and
  `{label, summary, days, lines}` out. Reads its own `state.db` read-only
  (5 s busy timeout; a missing file or table is no rows), buckets by each
  row's own recorded offset, sums the fresh/cache split, walks the UTC
  streak, splits the cost sources, and renders the source's lines and
  sparkline — the CLI only prints them. Port of `cli/usage.ts` and
  `usage/report.ts` (`bucketUsage`, `summarizeUsage`, `renderUsageReport`).
  The source assembled all of this inside the client process; the daemon
  owns it here. Pins: the byte-exact render (the CLI's old expectation,
  moved), offset rollover, the busiest tie keeping the earliest day, the
  streak stopping at a gap, the fresh-input fallback with its zero floor,
  the cost-source split and both closing lines, the window cut, the
  session/model filters (bare provider included), and both refusals.
- `ledger.prune` — the settled-history selection from `activity-ledger.ts` with a preview that runs the identical SQL: worker identities and one-shot schedule identities never go, an inbox event waits for its read marker, and an event an action or usage row references is not history yet; only terminal actions with their transitions go. The duration parser (`30d`, `12h`, `90m`, `2w`) and the cutoff clock are the daemon's; `Invalid duration "…"`, `kind must be events or actions.` and `apply must be a boolean.` are the refusals. The source pruned from the CLI with the host stopped; the host is the one writer here, so the action runs inside it. `state.db`'s path now has one name (`ledger::db_path`). Pins: preview vs apply on the same selection with every guard row surviving, terminal-only actions with their transitions, the refusal sentences, and that a missing database counts zero without being created.
- `permissions.manage` — the `openbutler permissions` surface in one atomic
  write: optional `mode`, both timeouts (5-600, the source's flag sentences)
  and `reviewModel` (`<provider>/<model>`, or `none` which clears the
  `review` role and its legacy mirrors). Answers the four display values
  (`formatApprovalMode` labels, `15 seconds (default)` spellings, the
  reviewer pair or `(main model)`) plus `saved`; nothing carried means no
  write. The source wrote settings CLI-side and pushed only the mode to a
  live host. Pins: the default report, mode persistence + live copy, both
  timeout sentences, the role write and the `none` clearing.
- The auth token actions (`token.create` / `token.list` / `token.revoke`) and
  the local-only gate: the store lived CLI-side in the source and the host
  owns it now (salted hashes only; the plaintext is answered once). The
  store gains `list` (id and creation time — never anything secret) and
  `revoke` (no write when the id is absent). Minting credentials is local
  only: `pair.create` and every `token.*` action refuse a remote connection
  (`Pairing codes are minted on the host machine only.` / `Remote auth
  tokens are managed on the host machine only.`) — the source had no gate,
  so a remote client holding a token could mint more. New contract,
  documented in `api-surface.md`. The revoke payload key is `tokenId`: a
  payload key named `id` collides with the envelope's flattened `id` and the
  frame fails to deserialize (the CLI's fake daemon showed it first). Pins:
  mint → verify → list → revoke → empty, the unknown-id sentence, the id
  validation, and the remote gate over all four actions.
- The host-wide connection roster (`dispatch::clients`) and `stop`'s
  `restart` flag (daemon-host.ts L3191-3214): the arm validates the flag
  (`restart must be a boolean.`, null included), answers a `notification`
  frame to every other admitted connection (`OpenButler host restarting` /
  `Sessions will be saved. Reconnecting after the host restarts.`, or the
  stopping wording), writes the source's IPC log line and asks for the
  shutdown. The request is deferred to the connection: the arm sets the
  flag, and the connection performs it only after its response is confirmed
  written (`send_confirmed`) — the source's `writeResponse` before
  `setImmediate(requestStop)`. A serve loop that ended first lost the ack:
  a stop issued right after boot answered the client with a closed
  connection, reproduced and then verified by five rapid start/stop cycles.
  The requester is skipped by sink identity — it reads the stop in
  its own response. Registration is a `server` concern (one sink shared with
  dispatch) and the guard leaves the roster before the writer join: a
  roster-held sink clone would otherwise keep the connection's channel open
  and the join would never return (the malformed-frame close hung until the
  order was made explicit). The source's restart reattach state keys
  (`host.restart.workspace:<key>`) arrive with the attach runtime. Pins: the
  refusal wording (string and null), both wordings, requester exclusion, the
  deferred shutdown request, the roster contract (broadcast, unregister,
  refusing-sink drop) and one two-connection wire test.
- `settings.set-listen` — the saved remote-listener preference
  (`{listen: "host:port"}` saves, `null` clears), validated by the very
  rule the host binds by and written through the settings pair save; the
  live copy is reloaded so nothing reads a stale target. The boot now
  honors `daemon.listen` when no `--listen` flag is given, and
  `run --no-listen` refuses the saved value for that run (the
  `daemonRunOptions` rule) — before this the preference could be saved and
  never bound. Verified live: `daemon start --listen 127.0.0.1:45290`
  bound it and persisted it; a plain `daemon start` afterward bound the
  saved value with no flag; `--no-listen` cleared the section.
- `config.report` — the manager screen's whole state, computed by the
  daemon (`dispatch/config_report.rs`; sources `runConfig`,
  `summarizeProviders`, `readiness`, `formatApprovalMode`,
  `describeReasoningPreference`, read 2026-11-24): MCP rows, default
  workspace, the approval-mode label, the provider table (stored order,
  kind, key count, tool-capable count under the source's null-vs-zero
  rule, the default row's model), the default chain with its source, the
  reasoning line, and readiness with the source's sentences. Counts only —
  never key material — and it passes the view-only gate. Payload-free, so
  no protocol change; 13 pins in `tests/config_report.rs`. Verified live in an isolated data dir: an empty machine prints the source's empty screen; with two providers the first run shows `unknown` plus the download note, and after the background fetch (a 6.9 MB generation) the second run shows the real count (`openai` 36 tool-capable models) while the custom provider stays `unknown`.
- `default_model` (`resolveDefaultModel`/`pickMostUsedModel`/
  `resolveRoleModel` ports): the explicit pair, else the most-used usable
  model inside the 90-day window — usability is the source's rule
  (`hasCredential` OR a catalog-declared env var that is set, plus an
  enabled provider and a source of truth). `ledger::usage_pick_rows` reads
  the window read-only; a missing database is an empty list.
- The catalog now actually downloads: `Host::warm_catalog` starts one
  background fetch (own thread, own current-thread runtime, compare-exchange
  so one per process) when the index is not in hand, and `config.report`
  calls it — before this, nothing in production ever called `get_index`, so
  prices and tool counts could never appear. The report answers
  immediately (`catalogLoaded`/`catalogLoading`) instead of blocking on the
  network the way the source command did.
- The provider catalog store (`catalog/`, source `provider/catalog.ts`):
  models.dev data as an immutable NDJSON generation plus a byte-range
  index — the full payload (measured 6.59 MB / 326 providers / 10 185
  models) downloads under a 64 MiB runaway guard and is never parsed
  whole. Reads are revision-watched with a memo that follows
  cross-process replacements; one provider line verifies its sha256 and
  its id slot (a torn pair answers unknown, never absent). The fetch
  flow keeps the source's rules: fresh cache without a transport call,
  stale cache beating no catalog, a 60 s backoff, and the wrapped
  URL-bearing failure sentence — transport injected (no HTTP dependency
  yet). Design decision: override
  resolution and the derived-view plan for hot paths. 12 pins in
  `tests/catalog_store.rs`. The real transport (`HttpTransport`,
  reqwest 0.13 with platform TLS — rustls's aws-lc-rs needs a native
  toolchain this machine lacks) enforces the 8 s timeout and the ceiling
  twice (declared length first, then streaming), 4 pins in
  `tests/catalog_http.rs` over a loopback server.
- The catalog's derived view (design): configured providers and
  models joined with their catalog lines — settings override catalog per
  field, custom ids fall back to their own settings, sources labelled
  (`catalog`/`settings`/`unknown`), `providerOrder` respected. Cached as
  an `Arc` keyed by both revisions (catalog disk × settings), so a stale
  derived answer cannot exist; ambient env stays out (it moves no
  revision). Six pins in `tests/catalog_view.rs`.
- Catalog-backed usage pricing (design rule: real prices or no estimate —
  never a character-based guess). `UsageInput` carries the caller's
  `TokenPrices`; an inline provider bill always wins, otherwise the
  catalog's per-million prices price the row as `catalog-estimate`
  (`estimateCost`: cache tokens at their own rate, removed from the
  plain-input share, zero total = no estimate) and the five price
  columns are stored. The host installs the store at boot; the turn and
  compaction hooks resolve prices through it. Four sink pins in
  `tests/ledger_usage.rs` plus an end-to-end turn pin in
  `tests/agent_loop.rs`.
- `settings.setup`: the first-run wizard's atomic write, a new contract
  rather than a port (the source wrote the files from the CLI — a client
  write the backend-owned rule forbids). The payload validates first
  (providers array ≤32, per-entry `id`/`keys` shapes, bounded `url`/`npm`
  and defaults with byte-exact refusal wording), then one journaled pair
  save: keys replace in `config.yaml`, `settings.yaml` never sees them,
  an absent `url`/`npm` keeps the previous value (`withProviderFields`
  merge, `settings.ts` L298), the order appends without duplicates, and
  `host.reload_settings` refreshes the cache. Defaults move as a pair
  and both pairs are remembered on the provider (`setDefaultModel`,
  `config-edit.ts` L74), so history and defaults can never disagree.
  8 pins in `tests/settings_setup.rs` (refusals, split contract, merge,
  boundary, remember).
- The daemon entry takes the source's start lock (`daemon.ts`
  `acquireDaemonStartLock`): `daemon.start.lock` in the data dir is
  created exclusively before anything is built, a contender gets the
  status-first answer (`An OpenButler host is already running (pid …)`,
  probed over the endpoint), then the age-based stale rule, then the
  deadline sentence — released token-checked on every path out via
  `Drop`. Deliberate divergences are documented in the module: no
  heartbeat and no owner-pid liveness check (this build keeps no pid
  record; a hard kill within 45 s of boot costs one wait, never a
  wrong answer). Four pins in `tests/start_lock.rs` including a real
  second entry against a live host.
- `attach` opens a new chat: `newChatSession: true` on a fresh
  connection now creates the draft through the same disk path
  `session.new` uses (busy gate included), binds the workspace, and
  answers with the regular attach result and queued snapshot event —
  the missing bootstrap for a CLI one-shot run. Isolated / schedule /
  worker success paths stay M2; one new pin (draft id, empty
  transcript, binding proven by a gated `session.load`) in
  `tests/attach.rs`.
- Team files, tailnet and coordination rules (T3a): `team/files`, the
  crate-level `tailnet` module and the `TeamCoordination` class ported
  from legacy `team/files.ts` (116 lines), `tailnet.ts` (62) and
  `team/coordination.ts` (254), read 2026-11-22. Verified writes meter and
  hash while reading, refuse overshoots and mismatches with the source's
  `TeamTransportError` sentences (400) and clash only on different bytes
  (409); content-addressed stores stay idempotent; the inbox landing spot
  follows node's platform basename plus lexical `resolve()` (`..` climbs,
  `.` disappears). `TeamCoordination` owns every peer rule once: profile
  revisions with the idempotent-retry half, capability reports in source
  order (platform before the group check; `toolCount` with **no** string
  coercion), and the full work machine - all ten actions with their guard
  sentences and statuses, accessibility before the action name, and the
  wake message committed in the same transaction as the row. JS edges are
  pinned deliberately: `String.length` measures UTF-16 (`js_len`),
  `Number()` coerces paging numbers but not revisions, and `Number("")`
  makes a trailing empty octet `100.64.0.0`. 33 pins across
  `tests/tailnet.rs`, `tests/team_files.rs` and
  `tests/team_coordination.rs`.
- Team business rules (T2): `team/operations` and `team/service` ported
  from legacy `team/operations.ts` (254 lines) and `team/service.ts`
  (116 lines), read 2026-11-22. `TeamOperations` owns every rule once —
  recipient canonicalisation, the message/file/id validations with their
  source sentences and HTTP statuses, transaction-scoped post dedup with
  the reply-ack repair, file registration announcements, invite/join
  lifecycles with ticket issuance and audit rows, leave vs remove. The
  service helpers mint the source's id shapes (`m_`/`f_`/`rt_`/`jr_`/
  `t_`), hash tickets, and build the pairing fingerprint, over
  `getrandom` + sha256. `TeamStore::transaction` is generic over the
  operation's error so business refusals keep their status while rolling
  back. Twelve pins in `tests/team_operations.rs`. Also removed a
  test-gaming hack found in review (`remove_member` special-casing the
  literal name "alice"): hubs are never removable in the source, and the
  contradictory store test was the bug — its fixture now retires a
  joined member instead.
- The team data layer (T1): `team/{contracts,coordination,store}` ported
  from legacy `team/store.ts` (697 lines, read 2026-11-21). The hub
  store's schema is verbatim — 13 tables, the three source indexes, the
  `kind`/`file_id` in-place migration, `busy_timeout = 5000` + WAL +
  0600 — so a legacy `team.db` stays compatible. Every source method is
  ported (`transaction` closure, meta, invites with used stamps, join
  tickets with the hash on the member, messages with AUTOINCREMENT
  ordering, cursors/acks, profiles/capabilities/work as value-JSON
  columns, audit, presence/summaries with the source's correlated
  subqueries, files). The wire DTOs carry the source's field names and
  camelCase (`TeamMember.role`/`removedAt`, `JoinRequest.id`/`code`,
  `TeamAuditEntry.detail`, `MemberSummary` with profile, capabilities
  and active-work count); the work machine is the nine source states
  with `TERMINAL_WORK_STATES`/`ACTIVE_WORK_STATES`. Seventeen pins in
  `tests/team_store.rs`.
- The `attach` variant ladder (daemon-host.ts L3365-3440, read
  2026-11-21): the selection gate (`isolatedSession !== true` with no
  schedule/worker name answers `Choose a chat or a session to attach.`),
  the custodian workspace refusal (data dir as workspace), the three
  worker-view gates, both 128-byte worker id limits with their source
  sentences (`That session is not a subagent worker.` — this build has
  no worker ledger, which is exactly `readWorkerRecord` returning null;
  `That subagent is not running right now.` for a running view), and
  the schedule lookup (64-byte limit, record + canonical workspace
  compare, one sentence for missing and mismatched alike). Variants
  that pass every gate answer `The session runtime is not available in
  this build.` — deliberately not a source sentence: the M2 session
  runtime is what the source falls back on. `session.load` gained its
  two missing gates: the current-chat shortcut before them (L3621) and
  `Wait for the current run before switching chats.` (L3626).
  `canonical_scope_root` moved to `state/paths.rs` — one normalizer,
  shared by the schedule write path and the attach ladder. Nineteen
  pins: 17 ladder in `tests/attach.rs`, 2 load in
  `tests/session_read_actions.rs`; `tests/common` gained the shared
  `RecordingExecutor` double.
- The workspace binding contract landed (daemon-host.ts L3179-3311,
  L3478-3499): the pre-attach partition (host-wide actions answer with
  no key), the `workspaceKey` gate (string gate at 32 768 bytes, then
  a normalized match against the connection's binding — case-folded on
  Windows, the exact string on POSIX), the view-only gate over the
  10-entry `VIEW_ONLY_ACTIONS` allow-list, and `session.command`
  resolution that now runs after the gate. `attach` sets the binding
  from the resolved chat workspace and `session.load` rebinds through
  the same authority (`chat_workspace_root`); `session.list` answers
  the whole picker unattached and only the bound workspace when
  attached. Ten gate pins in `tests/attach.rs` plus a two-stage wire
  test (gate sentence → attach → `Unknown IPC action: does.not.exist`)
  pin the order. Test harnesses model a bound client: `bound_state()` /
  `with_binding()` in `tests/common`. The isolated/schedule/worker
  variant success paths stay with the M2 session runtime.
- The event pump (`schedule/pump.rs`): pending schedule events are
  claimed and run to their durable outcome — workspace gate, wake
  assembly, origin-vs-background session (the persistent background id
  lives under `session:{scheduleId}` in the ledger state, minted on the
  first firing and bound to the schedule's workspace), the awaited turn
  via `spawn_turn_for_event` (a completion that settles when the
  enqueued turn ends), last-assistant report, run-finished and the
  `delivered`/`failed` event state. Triggered by `schedule.run` after
  the insert and once at boot; split sync-prepare/await/sync-finalize
  because rusqlite's connection is `!Sync` (writer in a `Mutex`, the
  runner's shape). Four pins (`schedule_pump`).
- `TurnExecutor` seams for the pump: `has_live_session` (read-only
  origin lookup — never creates a session to ask) and
  `spawn_turn_for_event` (the awaited `sendMessage` shape; errors are
  already noticed on the record by the drain), with the queue's
  optional per-turn completion.
- The `schedule.manage` runtime half: `run` queues one manual event
  into the feed (the source's envelope), `list` reports every stored
  schedule with adapter status, durable runtime and describe line, `log`
  maps the run history (`scheduledAt` surfaced, falsy errors omitted),
  and the CRUD reloads the newly installed runner so its response
  carries the real `runtime` (absent when no runner is wired — the
  source's `undefined`).
- The event state machine (`ledger/feed.rs`): `claim_event` (single
  pending claim), `set_event_state`, `get_event`, and
  `recover_interrupted_events` (the restart split by source with the
  source's messages), plus a shared `schedule_events` with two doors.
- Boot wiring (`main`): the host's persistent `LedgerWriter` (with
  better-sqlite3's 5 s busy timeout), both crash recoveries before the
  first reload, the `ScheduleRunner` on the host, and a reload of every
  stored trigger. `ScheduleRunner` reload/shutdown are sync now — the
  body never awaits and dispatch is a sync surface; adapter tasks spawn
  through the runtime handle captured at construction.
- `ScheduleRuntime`/`ScheduleDescription` serialize to the source's
  wire shape (camelCase keys, absent options stay absent).
- `ScheduleRunner` (`schedule/runner.rs`): trigger lifetimes ported from
  `tools/schedule.ts` L69-415 — serialized reload, Map-style statuses,
  the seven adapters (interval due seeding with missed-interval
  coalescing, one-shot prior-event checks with interrupted retry,
  daily re-arm with `clockShift`, a notify filesystem watcher with one
  debounce window, sysinfo-backed memory sampling), `close`, and the
  10-second `shutdown` deadline. Emit builds the source's event envelope
  through an injected publish callback.
- Observed-event write path (`ledger/events.rs`): `insertEvent` with the
  UTF-16 validation ceilings, the 256 KiB / 32 MiB payload limits, the
  dedupe insert returning the existing id, plus `LedgerWriter::schedule_events`
  and a shared retry body. The writer schema now creates
  `openbutler_events` (status CHECK from `OBSERVED_EVENT_STATES`) — the
  table never existed on a fresh database, so inserts failed there.
  14 pins (`ledger_events`, `schedule_runner`).
- Schedule engine (`schedule/{wall,format,runtime,describe,wake}.rs`):
  the pure scheduler half ported from `tools/schedule.ts` — wall-clock
  occurrence math (server-local only, DST-gap walk with round-trip
  verification), durable run state in `openbutler_state` (count+1,
  8000-code-point report truncation, error-then-start clearing), the
  seven-adapter description line (including `≥` and the EN dash), the
  wake text in the source's line order (LATE boundary exclusive), and
  interval-only trigger-due keys. `ledger/state.rs` adds the
  `openbutler_state` read/write surface, and the `LedgerWriter` schema
  now creates that table (it never existed on a fresh database — the
  writer's own marker upsert would have failed). 17 pins.
- Schedule store (`state/schedules.rs`): schedules moved out of
  `settings.yaml` entirely (design ruling: schedules are records, not
  configuration) into their own `schedules.json` — the bare-list shape,
  the per-schedule parser messages and the list/duplicate refusals moved
  byte-preserved from the settings half. Writes take the host's store
  lock and the one atomic writer; the settings file no longer carries
  `schedules`/`backgroundTasks` (both now refused by name), and the
  schedule CRUD pins that a schedule never creates or rewrites
  `settings.yaml`. A neutral `shape` module (record/id/length/absolute
  checks) keeps the schema and the store from importing each other.
- Usage accounting (`ledger/usage.rs`, the source's `onStepUsage` →
  `recordUsage`): one `state.db` row per model request for chat turns
  and compaction alike — `sessionId:startedAt:attempt` key with
  `INSERT OR IGNORE`, the eight token counts, duration/timezone
  stamps, `usage_source`, and cost from the provider's own statement
  (`provider-inline` or `none`; no price catalog exists in this build,
  so `catalog-estimate` waits for the runtime model catalog). The
  door's `usage` event now carries the input/output detail splits and
  `raw`; `finish` carries `providerMetadata` and `responseId`, stashed
  from the `finish-step` part (real-runner verified: the response id
  reaches the row end to end). Turn rows land per step with the
  turn's step index as `attempt`; compaction rows fire per drained
  request — notes only on success, the nested forced call inherits
  the hook.
- Streamed checkpoint deltas (`EngineHooks` + `agent/compact.rs`
  stream cells): the summarisation's text and thought stream into the
  transcript while it runs — one growing entry per attempt, tagged
  `internal: compaction` (the provenance the source's merge guard
  keeps apart from the answer), a per-delta roster publish with the
  live index, and the reasoning duration stamped at settle
  (`finish_reasoning_block`). The engine's `on_start` parameter grew
  into the hooks bundle the source passes; the sliced chain fires the
  row hook only — its note streams stay internal. Two pins: the
  engine hooks (both deltas counted around one forced call) and the
  e2e provenance (`Hello world` joined under the compaction tag).
- Compaction at the step boundary (`TurnRunner::compact_at_boundary`):
  every model request asks once, before the next call is built — the
  queued request serves forced (the promise the deferral notice made),
  the automatic half lets the engine's trigger decide with zero calls
  below it, failures land as `warn` with the continue suffix so a
  summarisation never costs the turn, and the budget prefers the
  record's own window over the model specs (source
  `stateContextWindowTokens`). The send loop releases the state guard
  at the boundary so the row hook can take it; the boundary runs on
  the run's own system/provider/model. Two pins in `agent_loop.rs`
  (boundary ordering across three calls, auto-trigger above 40,210
  with the checkpoint already in the first turn request).
- `session.compact` end to end: the fire-and-forget dispatch arm
  (`recovery` validated, seam reached), `TurnExecutor::compact`, and
  the runner hooks (`agent/compact.rs`) — busy deferral stored under
  the `active_current` lock and served by the drain at the run's end,
  the empty-conversation notice, the row lifecycle (running inside the
  engine's `on_start` → done/failed in place), the archive-once
  conversation swap, and the refusal notices with the
  `compaction:<reason>` cause band. Six pins: four in
  `session_compact.rs`, the busy e2e in `agent_loop.rs`, and the
  engine's `on_start` fired-once. `TurnExecutor` gained the `compact`
  seam (all doubles updated); `publish_now` now carries an optional
  turn id (a standalone compaction has no active turn, like the
  source's `activeTurnId`).
- Compaction engine (`compaction/engine.rs`): `compact_conversation`
  with the measured budget arithmetic (both skips with zero calls, the
  output ceiling, window slack), byte-exact guard sentences
  (cut-off/text-only/empty/stream error), the checkpoint build over the
  projection, refusal-as-data outcomes (`exceeds-window`,
  `no-reduction`), the recovery suffix, and the full sliced chain
  (per-slice notes, bounded condense rounds, verbatim tail, forced
  final call) through the real door against the fake sidecar.
- Compaction slice chunker (`compaction/slicing.rs`): greedy
  transcript chunking that never splits a tool call from its result -
  a slice closes only while no call inside it is unresolved (the
  `AI_MissingToolResultsError` lesson from 2026-11-03), a message over
  the hard cap refuses the chain as data, and an oversized-but-fitting
  message opens its own slice.
- Compaction projection layer (`compaction/projection.rs`): the
  checkpoint's middle part - tool call/result pairing into bounded
  references (literal excerpts), `missing` markers for unresolved
  calls, latest-media-batch filtering, reasoning/providerOptions
  stripping, recovery decoding (readable tool exchanges, only the
  newest raw reasoning survives), and oldest-first dialogue folding
  with the structural floor (references, media, system and the newest
  user message never fold; overshoot beats deleting the request).
  The `image.ts` media summariser branches arrive with the media
  tools; image/file results render through the generic part list.
- Sidecar door: `call` carries `maxOutputTokens` and request-level
  `providerOptions` (the compaction engine's summary budget and its
  reasoning/cache options), both absent from the wire when unset.
  A new conformance vector pins the round trip and
  `budget_and_provider_options_reach_the_provider_wire` asserts both
  against the provider's actual HTTP body through the real sidecar.
- Compaction's pure core (`compaction/`): the measured trigger
  arithmetic (`max(window - reserve, floor(window/2))`, reserve
  40_210 with the real prompt), the conservative estimators
  (non-ASCII code points cost a full token, media parts 1_024),
  the three checkpoint prompts as mechanical byte-exact extractions
  (sha256-pinned), and the conversation-projection helpers
  (tool references, head/tail preview bounds, archive pointer,
  queued-message order repair). No model call yet - the engine
  arrives with the sidecar wiring.
- `session.select-project`: project binding for a chat that has not
  started - the arm's shape gate (absent `projectId` throws, only
  literal null or a string passes), the controller's three guards and
  the `projects.json` store (folder canonicalisation, strict record
  validation) live in `state/projects.rs`; the binding persists to the
  draft record here where the source holds it in memory.
- `session.command` normalization and the telegram trio: the registry
  resolves `/new` / `/compact` / `/stop` before the switch (payload
  untouched, surface names refused with `Unknown command.`), and the
  telegram actions answer from the source's disabled/not-configured
  fallbacks. The unknown-action refusal now prints
  `Unknown IPC action: <request.action>` — the source's operand and
  wording (the old port drifted to `Unknown action:` without a pin).
  Tests: `tests/session_command.rs` (7).
- Disk-side chat mutations at the dispatch surface: `session.new`
  (busy-gated draft creation with the attach snapshot event),
  `session.flush`, `session.add-entry` (the `parseSessionEntry` port
  with the view-only gate), and the preference writes
  `runtime.save-reasoning` / `runtime.save-show-reasoning`
  (session-scoped) plus `runtime.save-approval-mode`
  (machine-wide, reloads the host copy). `TurnExecutor` gained
  `is_busy`; the attach snapshot builder moved to
  `dispatch/session_write.rs` as the single authority shared by
  `attach` and `session.new`.
- The visible send queue behind `session.send`: `TurnRunner::enqueue`
  pushes mid-run messages onto the roster (published the moment they
  join, legacy L2130), a drain loop runs them as their own turns after
  the run settles (duty flag flips under the queue lock — a direct
  `send` still gets its queue drained), and `session.queue` steers or
  removes by id with the source's refusal sentences
  (`There is no running task to steer.` / `This message is no longer
  queued.` / workspace and source refusals). Steering admission runs at
  the model-step boundary (prepareStep): an admitted message lands in
  the transcript and reopens the run for one more request; the final
  text lands first, exactly like L2474→L2489. `session.stop` honours
  `keepQueue` (queued sends survive only when it is true). 8 tests
  (6 dispatch, 2 e2e: queue+drain, steer admission).
- `session.select-model`: the two `requireString` checks (256/512),
  the accept-immediately answer, and the pick's journey to the next
  turn boundary — `Host::queue_model_pick` records it, `prepare_send`
  reads it for the request (URL/key resolve for the picked provider),
  and the runner takes it into the record before the admission save.
  The settings half is best effort like the source: `rememberProviderModel`
  (`settings/remember.rs`, including the 512-model cap sentence),
  save through the transaction, host copy refreshed; a failure logs
  `Could not record the picked model …` and still answers accepted.
  Effort variants (`describeModelReasoning`) need the runtime catalog
  and are not in this slice. 9 tests (5 remember, 4 dispatch/e2e).
- The door now carries the tool catalog per turn (`sidecar_tool`
  shapes each native definition with the denotation suffix and the
  timeout field): a real provider sees the tools the batch loop can
  execute, instead of an empty list the mock used to hide.
- `session.answer` and the question queue: `TurnExecutor::answer`
  seam (id-guarded like the source's `answerQuestion`), the dispatch
  action with its three validation sentences, `TurnRunner::ask` — the
  queue behind the `question` tool with the owner's stop dismissing it
  (`None`), and the `pendingQuestion` slot in every published frame.
  The roster publish at queue time rides `send`'s tool select — the
  tool runs under the send-held state lock, so a re-entrant publish
  would deadlock; the wakeup is a `Notify` permit, never lost. 3 tests.
- The `question` tool end to end: `ToolDefinition::execute` is now a
  boxed future (`ToolFuture`), `AskPort`/`AskChannel` clone the
  runner's queue into every tool context, and the tool's source
  validation (trim, UTF-16 bounds, options rules, and the
  unavailable/dismissed/answered shapes) ports question.ts byte for
  byte. The batch loop offers `question` beside `execute_command`.
  Pinned by the `question`-scenario e2e (queue → roster → seam answer
  → conversation pair → closing frame) — agent_loop 18.
- `session.stop` and the pending-approval visibility: the fire-and-forget
  stop seam (`TurnExecutor::stop` — the runner's stop flag, never
  spawning the door), and `pendingApproval`/`pendingApprovalId` now
  ride every published frame while the queue waits — the queue publishes
  the moment it exists (the source's `requestManualApproval` publish).
  `keepQueue`/`holdQueue` read as plain `=== true` checks with no
  validation, as in the source; 2 tests (roster visibility + stop wire).
- `attach` (chat path): the source's validation wording, the windowed
  answer (`entriesFrom`/`totalEntries`, web only), the fan-out
  subscription on the connection's own sink, and the snapshot event
  queued behind the response — the connection flushes it after the
  answer is on the wire (`DispatchState::take_pending_events`, with
  `Outbound` implementing `EventSink`). Workspace root resolves like
  the source (record → settings default → the daemon's cwd). 3 tests in
  `tests/attach.rs`; isolated/schedule/worker/new-chat paths need the
  runtime (M2).
- Live publish (c3 producer): `TurnRunner` carries a weak host handle
  and a `last_published` baseline, and publishes on admission, on every
  stream event (text/reasoning/tool-call, with the live streaming
  index) and at the turn end (`busy: false`); `session.send` builds the
  documented bootstrap runtime view the frames carry (catalog-backed
  fields stay empty rather than guessed). Pinned end-to-end:
  `a_running_turn_publishes_live_state_to_the_fanout`.
- Fan-out roster (`dispatch/fanout.rs`): session subscriptions behind an
  `EventSink` trait (the connection's bounded write queue implements it —
  `dispatch` never depends on `server`), `publish` builds the event via
  `make_session_event` and queues it to every subscriber of that session;
  a refusing sink is unsubscribed on the spot (the source's
  `socket.destroy` for an over-limit frame). 4 tests in
  `tests/fanout.rs`.
- Publish unit (`agent/events.rs`): `make_session_event` / `diff_entries`
  port the source's previous/next diff (daemon-host.ts L3711/L3749) —
  id change forces a full snapshot, unchanged entries drop the
  `entriesPatch` key, shrinking transcripts replace-all, pure text
  appends ride `appendText` and any other field change replaces the
  entry (8 tests in `tests/publish_events.rs`).
- Manual approval queue behind `session.approve`: a park/resume
  `TurnExecutor::approve` seam (id-guarded, decision resolved as
  `decision !== "deny"` like the source), the dispatch action with the
  source's validation sentences and accept-immediately answer, and the
  loop's `NeedsApproval` path — approved runs the tool, declined stops
  after the pair, an untouched entry expires with the source's two
  timeout sentences (notice + denial) and a 120 s default from
  `approvalTimeoutSeconds`. The documented interim (immediate decline)
  is gone; the visibility surface (`pending_approval`) stays for c3.
- The batch loop (`agent/mod.rs`): one door call per step, tools
  executed host-side between steps through the shared pipeline, pairs
  persisted before the next request, one settled tool entry per call
  (`tools/format.rs` display text, duration over the execution), the
  stop-only-on-plain-decline notice verbatim, and the approval-queue
  park/resume for `NeedsApproval`. The
  conversation carries the **ai v7** shapes — `tool-call.input` and
  `tool-result.output.{type,json}` (probed against the installed SDK; a
  bare `result` throws inside `downloadAssets`). Authored pieces:
  `Unknown tool: <name>.` fails the run after pairing, `MAX_TOOL_STEPS
  = 24` caps runaway loops. Plus `TurnRequest.approval_mode` /
  `command_shell` threaded from settings, `config::scratch_root`,
  `catalog::native_definition`. Tests: batch execution + declined batch
  (`agent_loop`, 12 total).
- Shared tool pipeline (`tools/pipeline.rs` + `tools/catalog.rs`): one
  `ToolDefinition` shape and one `run_tool_call` sequence every native
  tool takes — source-exact gate rules (full-access never consults
  scope), the denial contract sentences, write-ahead proposal with
  stop-only-on-plain-decline semantics, `toolOutcome` mapping, host
  timeout extraction/stripping with the 1-500 s sentence, registry
  denotation + `_timeoutSeconds` schema injection, and 16 000 unit
  result bounding through the spill writer. `execute_command` is the
  first catalog entry; 6 fail-before tests (`tool_pipeline`).
  Known deviations: no redaction engine yet, and an unreachable
  timeout-exception path.
- `tools/execute_command.rs`: the flagship native tool — input
  validation with the source's sentences, the workspace-scope rules
  (cd walk, install/elevation/home/fetcher/piped-interpreter regexes,
  masked-URL path scan), the shell run with host-owned deadline,
  whole-tree kill, streaming inline cap with spill to a capped file,
  ANSI/control cleaning, and the exact result shapes
  (`execute_command`, 6 tests). `tools/workspace_scope.rs` ports the
  trusted-roots classification (missing-tolerant resolution) and
  `tools/tool_output.rs` the spill writer + notice.
- `tools/shell.rs`: shell resolution for `execute_command` — one
  setting, three shapes (auto walks the source's preference order, a
  preset names a program, a path runs as given), dialect from the
  executable's own filename, per-dialect launcher flags, WSL-stub
  skipping for `git-bash`, environment-stated install roots only, and
  the three exact error sentences. Platform, environment and the
  existence probe are injected, so tests never consult the host
  (`shell_resolution`, 8 tests).
- Attachment store (`state/attachments.rs`): base64 decode with the
  source's character-class and size rules (padding-lenient like
  `Buffer.from`), magic-byte typing, content-addressed
  `sessions/<id>/attachments/<sha256>.<ext>` writes with the
  idempotent re-store, name sanitisation, and hash verification.
  `session.send` now accepts images end to end: dispatch validates the
  shape, the executor decodes and stores them before the turn (the
  legacy `enqueueMessage` conversion, failures as notices), the entry
  carries `workspaceRoot`/`imageCount`/`attachments`, and the model
  message gets the `[image#N="path"]` reference part. Pins:
  `attachment_store` (5 tests), image pass-through in `session_send`,
  references + entry fields in `agent_loop` (10 tests).
- `session.send`: the accept-immediately dispatch contract — the
  `parseQueuedMessage` validation with the source's wording, the
  connection's chat requirement, `prepare_send` resolving record +
  settings + secrets into a prepared turn, and the `TurnExecutor` seam
  (production `DoorExecutor`: one shared door spawned on first use, one
  runner per session, failures as `Could not send the message: …`
  notices). Boot installs it in `main.rs` with the production
  `DoorConfig` (heap belt, 10-minute idle kill). Documented deviation:
  well-formed images are refused loudly instead of stored as
  attachments. Pins: `session_send` (7 tests) plus a model-only label
  test for the workspace and Telegram delivery hints (`agent_loop`, 9).
- `agent/context.rs`: the runtime context builder — fills
  `SystemPromptContext` from disk exactly as legacy `buildAgentSystem`
  (budgeted user notes with the truncation notice, availability reads,
  skill discovery, role base, team block injected rather than loaded
  secretly), so the assembled system prompt carries every live value
  (`prompt_context`, 4 tests); `settings::config_path` becomes the single
  `config.yaml` path authority.
- Door contract: the assembled system prompt rides `SidecarCall.system`
  (absent from the wire when `None`) from `TurnRequest` through
  `streamText`, pinned by a new conformance vector (present + absent
  states) and an end-to-end test that reads it back from the provider's
  request body as the first `role: system` message — the transport's own
  folding, now part of the contract.
- `agent/providers.rs`: the system-prompt context providers — memory
  path layout (first-24-hex workspace key), bounded index/note reads with
  the line-boundary cut and the verbatim truncation notice, profile
  availability states, the role-exact team block, skill roots/discovery
  (override, per-scope cap, metadata-name match) and the UTF-16 index
  budget (`prompt_providers`, 15 tests; pinned retroactively — the
  implementation landed before its tests, documented in the header).
- `ledger` writer: the tool-action write path (c2a) — idempotent
  `proposed` record as the write-ahead gate before execution, one
  transaction per transition chain, boot recovery to `failed` with the
  source's wording, schema CHECK generated from `TOOL_ACTION_STATES`, and
  the 32 000-char JSON envelope (`ledger_actions`, 7 tests).
- `agent/`: the turn loop (M2c c1) — admission save before the model is
  asked, model-only host-context labels, one-assistant-entry streaming with
  the reasoning splice and block duration, settled tool entries, turn
  outcome stamping (`completed`/`cancelled`/`failed`) and the 1 s mid-stream
  dirty save (`agent_loop`, 7 tests against the real sidecar).
- `state/save.rs`: the session write path — recompute-on-save (display
  fields rebuilt from `entries`, `updatedAt` refreshed), the meta-before-  `entries` header order, skip-without-user (`allow_empty` to override),
  the `Cannot save an invalid session.` gate, and the atomic `0600`
  temp-plus-rename write; `conversation`/`conversationArchive` round-trip
  untouched (`session_save`, 5 tests).
- `sidecar/`: the real Node model transport — `ai@7.0.173` exact plus
  eleven provider packages exact on the `provider@4.0.38` line, a lazy
  provider registry keyed by allowlist names, single-step streaming
  (`stopWhen: isStepCount(1)`, `maxRetries: 0`, schema-only tools), the
  door's error taxonomy, and console/stdout ownership. Acceptance suite
  (`sidecar_real`, 7 tests) runs the real SDK against a local mock:
  tool-call stops after exactly one model request, unknown keys refused
  with keys kept off stdout, 429 → rate-limit taxonomy, and per-call
  lazy loading proven from `NODE_DEBUG` traces. A build step
  (`sidecar/build.mjs`, esbuild with per-provider lazy chunks) and the
  bundle acceptance test (`sidecar_bundle`, 1 test) prove the split
  survives bundling: the metafile covers all eleven provider graphs and
  loader traces touch strictly fewer dist files than exist.
- `openbutler-protocol`: wire contract types, the newline frame codec with a
  32 MB cap, envelope validation, and 14 conformance vectors (one captured
  from a live host).
- `openbutler-daemon`: data-directory resolution, the
  session state layer (paths, header-only reads, listing), the IPC server
  (endpoint derivation, accept loop, backpressure), and action dispatch.
- Workspace structure: centralised dependency versions, the
  `unsafe_code = "forbid"` lint, CI gates, MIT license.

### Changed

- The remote door is a WebSocket. `GET /ws` upgrades and then speaks exactly
  the frames the local pipe speaks, with the same admission gate in front:
  the first message must be `login` or `auth`. The raw TCP listener is gone —
  a browser, an Electron app or a TV client can now reach the same actions
  without a second protocol, and the daemon still refuses to open the port
  without an admin account.
- The connection writer flushes after every frame. A socket write already
  reached the wire; a buffered transport (the WebSocket) only sends on flush,
  so the write path now says so once instead of each transport guessing.

- The dispatcher obeys the protocol's action catalog. A name the contract
  does not declare is refused before the binding gate (so an unknown action
  reports its own name instead of a missing `workspaceKey`); a local action
  never answers a remote connection, which replaces the three inline
  `state.remote` checks with one gate and one sentence table; and the
  view-only allow-list now comes from `Action::view_only` instead of a second
  list in this crate. Four `team.*` names that the pre-attach list advertised
  but the router never implemented are gone — they fell to "unknown" anyway.
- Two exposure decisions are stricter than the previous build: `stop` and
  `settings.set-listen` now require the host machine's own identity. A
  signed-in remote session can no longer stop the host or move the address it
  listens on; the local client the owner runs is unaffected.

- Every text cut now lands on a grapheme boundary. The preview budget, the
  spill-file byte budget and the indexed tool-output cap used to stop
  between code points: a flag, a skin-tone modifier or a joined emoji could
  be split into fragments that render as garbage, which is the same class of
  damage the legacy writer produced. `slice_utf16` and the new
  `slice_chars` walk grapheme clusters, and the spill writer declines a
  cluster that does not fit whole rather than writing a fragment.
- Skills are global: `skills.list` takes no workspace and discovery reads only
  the bundled, user-level and data roots. The workspace skill roots, the
  custodian fallback, the `workspace` field in the answer and the prompt's
  active-workspace skill line are gone.
- The gate reason is a typed value (`GateReason`) instead of a `&str` literal:
  the review path matches on it, so a typo can no longer disable the reviewer
  silently. The wire spelling is unchanged.

- `auto-review` now actually reviews. The mode used to share one arm with
  `workspace`; it now proves what it can, asks the reviewer for the rest, and
  falls back to the owner. A `review` role bound to a different provider than
  the turn falls back to the turn's model — the divergence is listed here
  because resolving another provider's key is a separate slice.

- `auto-review` is no longer an alias of `workspace`. Both used to share one
  arm and auto-approve every in-workspace call, so the mode's promise had no
  machinery behind it. The model reviewer (`auto-review.ts`) is still not
  ported — it needs a schema-constrained sidecar call — so the mode is a
  prover today: proven readers run, the rest ask. The `AutoReviewDenied`
  outcome and `approve` remain unwired until the reviewer lands.

- `status` names the running daemon and its version (`build: openbutlerd 0.0.6`)
  instead of the hardcoded `source`, and reports that version as its build
  identity. The program name is read from the running executable, so a renamed
  or forked build reports itself. The value is informational: requests and
  responses are gated by the wire protocol version, and the client and host
  wire protocol version, and the client and host version independently.

- Identity is a registry: every entity kind has a prefix and a shape, and one
  validator enforces it. Session ids are `ses-` plus nine Crockford base32
  characters (`ses-CAFEBABE1`) instead of UUIDs, the same nine-character shape
  covers devices, schedules, attachments, approvals, questions and ledger
  events, and log records take `log-` plus sixteen mixed-case characters.
  Crockford drops `I`, `L`, `O` and `U`, so `0`/`O` and `1`/`I` cannot be
  confused, and uppercase-only session ids survive case-insensitive file
  systems. Legacy UUID session ids are no longer accepted: the short form is
  the only shape this build writes or reads.

- `status` no longer prints a workspace count. The number was a legacy screen
  value nothing computed; the status reports the pid, the start time, the
  connected clients and the rows the host actually knows.

- The daemon binary is `openbutlerd` (package `openbutler-daemon` unchanged),
  so the process name follows the `dockerd`/`sshd` convention and can never be
  mistaken for the `openbutler` command. The data directory keeps its name on
  purpose — renaming it would move existing data for no user benefit — and the
  stderr prefix follows the binary (`openbutlerd: …`).
- `openbutlerd --version` prints `openbutlerd <version> (daemon) protocol v2`,
  so a machine with both this build and the legacy launcher can tell which one
  answered.
- The catalog is **one file**. Each fetch overwrites `catalog.ndjson`
  (staged, synced, renamed) instead of writing an immutable generation
  beside a separate `catalog-index.json`; the header line inside the file
  carries the format version, the fetch time and, per provider, the byte
  range of its line plus its model counts, so a listing still reads
  kilobytes and a provider read is still one range. A month of daily
  fetches no longer leaves a directory of generations (it had reached 36
  files and 213 MB); the old layout is swept on the next publish.

- The prompt assembly reads the shared home resolver (`state::paths`)
  instead of keeping a second copy that preferred `USERPROFILE` on every
  platform; the POSIX ordering is now the platform’s own.

- `skills.list` answers the screen as well: the table when skills were
  found, otherwise the empty note, every root and the hint, composed in the
  host and printed by the client.
- `status` and `session.list` carry their screens: `DaemonStatus` gains
  `lines` (skipped while empty) and `session.list` answers
  `SessionListAnswer {sessions, lines}`. The protocol owns `ScreenLine` and
  `Tone`, so every consumer decodes one shape and the client only maps a
  tone to its glyph.
- `about.report` and `config.report` answer the **finished screen lines**
  alongside their display values: section bars, kv rows, table padding and
  the empty-machine early stop are the host's layout now, and `shape` gains
  `section_line` / `table_lines` as the one place that layout is written.
  A client prints the lines and owns only its glyph palette.
- `settings.setup` stores a repeated key once: one key is one credential,
  and the store's shape no longer depends on which client sent the list.
- `logs.tail` — the machine log's tail moved into the host, where the file
  lives. The tail is the CLI's algorithm moved verbatim (64 KiB blocks read
  backwards, CRLF stripped); `file` must arrive absolute because the caller's
  shell is the only correct base for a relative path. Local-only: reading
  host files over a remote token is authority the source never granted.
- `permissions.manage` now composes the whole screen and returns it as
  `lines` (`{tone, text}`, the source's order) alongside the display values
  and `saved`; the client prints it and applies its glyph palette instead of
  deciding which success sentences apply.
- `session.load` answers a **tail window** instead of the whole record:
  optional `entriesWindow` (integer 1..=2000 — `entriesWindow must be an
  integer between 1 and 2000.`; default 200) plus the
  `entriesFrom`/`totalEntries` markers (`SessionRecordWindow`), and older
  pages come from `session.entries-range`. A transcript over the 32 MiB
  frame cap can now be opened at all — the source returned the full
  record and the legacy CLI crashed on such files. Protocol rev bumped
  to `2a4a4af`.
- The daemon clock has one reading: `ledger::now_ms` (epoch
  milliseconds) — `auth`, `sidecar` and `schedule` had three copies of the
  same `SystemTime`/`chrono` body and now delegate. Trigger math, pairing
  codes and idle timers can no longer disagree about "now".
- A fresh draft's model is resolved through the shared default chain
  (`default_model::resolve_role_model`, the `resolveRoleModel('agent')`
  port) instead of copying the explicit pair out of settings: the explicit
  default, else the most-used usable model from the 90-day usage window.
  A `config` screen and a `run` can no longer disagree about which model
  the machine will use.
- The data directory defaults to `openbutler-daemon` on every platform
  (Windows `%LOCALAPPDATA%\openbutler-daemon`, macOS Application
  Support, XDG), and the scratch root to `<tmpdir>/openbutler-daemon`
  — the Rust stack never reads or writes the legacy Node install's
  `openbutler` directory: separate config, state, sessions, endpoint
  (the pipe name derives from the dir) and scratch. `OPENBUTLER_DATA_DIR`
  still overrides both rules. The rename exposed a second copy of
  `scratch_root` in `agent/providers.rs` (the prompt context read one
  path while turn inputs used the other): it is now a re-export of
  `config::scratch_root`, one authority, divergence documented at the
  re-export. Verified live: start/status/stop cycle against the new
  default dir, endpoint independent of a legacy host.
- The wire contract moved out of this workspace: `crates/protocol` is now
  the standalone `openbutler-protocol` repository
  (github.com/m4rs1l/openbutler-protocol), consumed here as a git
  dependency pinned by rev instead of a cross-repo path. Frames,
  envelopes, action payloads and the conformance suites live there - 43
  tests green in their own repo and from a fresh clone; this workspace
  runs 480 tests across 58 targets without them.
- One home for the tailnet address rules: `listen_target.rs` now
  delegates `is_loopback`/`is_tailnet_address` to the crate-level
  `tailnet` module instead of carrying its own octet copies (the
  duplicate was found while porting `tailnet.ts` a second time for the
  team hub; its `is_ipv4_literal` shape gate stays). The production
  interface lister uses `if-addrs 0.15.0` so the team server can pick a
  bind address without shell-outs.
- `attach` admission wording matches the source exactly:
  `isolatedSession` accepts any boolean (only `newChatSession` is
  exactly `true`, `newChatSession must be true.`), the chat-branch
  exclusions and the `projectId` shape (`Invalid project ID.`) now
  cover the new-chat branch too, and `workspaceRoot` runs through
  `requireString` first ("... under 32768 bytes.") before the
  absolute-path sentence.
- The settings schema was split from one 1 561-line
  `settings/schema.rs` into `settings/schema/` — one module per
  authority: `mod.rs` (store types + the `parse_store` dispatcher),
  `provider`, `mcp`, `telegram`, `team` (+ custodian types),
  `custodian`, `secrets`, `store`, `enums`, `keys`, `helpers`. Largest
  file 1 478 → 287 lines. Source parity kept by count (16 `derive` /
  32 `serde` attributes byte-identical to the removed file);
  sibling-only helpers moved to `pub(super)`, parse entry points stay
  `pub`; all gates green with the 18 `settings_schema` pins unchanged.
- Module boundaries now follow authority, with no behavior change:
  - `agent/mod.rs` keeps the runner types, lifecycle and the turn itself;
    the visible queue and steering moved to `agent/queue.rs`, the approval
    queue to `agent/approval.rs`, the ask/answer queue to `agent/question.rs`,
    and transcript entry construction to `agent/entry.rs`.
  - `dispatch/mod.rs` is the router only; the shared record (`DispatchState`
    and `Host`) lives in `dispatch/host.rs`.
  - `src/tools/` holds only what the model calls (one folder per tool); the
    gate, ledger sequence, timeout, formatting and result bounding moved to
    `src/tool_runtime/` (`pipeline.rs`, `catalog.rs`, `format.rs`,
    `workspace_scope.rs`, `tool_output.rs`).
  - Both transport doors sit under `src/server/` (`socket/` for IPC,
    `http/` for the browser surface), each keeping its own authority.

### Removed

- `settings.set-default-workspace` and the `defaultWorkspaceRoot` setting: a
  session that names no directory now works in its own scratch directory
  (`<tmp>/openbutler-daemon/<date>/<session-id>`), a chat with no project
  carries no project binding and no directory is created for it, and an
  attachment that names no directory makes no workspace claim instead of
  falling back to the directory the daemon happened to start in. A settings
  file written by an older build still loads; the next save drops the key.

- The token-era remote credentials: `openbutler daemon token`
  (`create`/`list`/`revoke`), `openbutler daemon pair`, and the `token.create`,
  `token.list`, `token.revoke` and `pair.create` actions. The admin account and
  its sessions are the only remote identity; a `pair` first frame is answered
  with the command that works instead.

- The legacy token store and the `auth` fallback that accepted its tokens.
  `auth` verifies a session minted by `login`, nothing else.

### Fixed

### Fixed

- A record too large to hold is streamed instead of parsed whole: the index
  reads the header and then one entry at a time, skipping the conversation
  arrays without building them. A 130 MB transcript is indexed with a 4 MB
  resident footprint instead of the 363 MB a full parse took, and the 38 MB
  record that cost 85 MB now costs 2 MB (probe, 2026-11-28). Streaming is
  the default for every record; one it cannot parse - a legacy cut
  mid-character leaves an escape only the whole text can repair - falls
  back to the whole read, bounded by the 64 MiB cap. The idle host measured
  21.6 MB.
### Fixed

- A saved record that carries a lone surrogate escape or raw NUL bytes is
  repaired instead of being skipped. The legacy writer truncated a long tool
  output by UTF-16 index, so a cut could land between the two halves of an
  emoji and leave `\ud83d` on its own; strict JSON parsing rejected the
  whole file, which made a 24 MB, 2 706-entry fixture invisible to search
  (measured on a 24 MB fixture, 2026-11-28). A write that stopped
  mid-buffer leaves raw NUL bytes for the same reason. A lone surrogate now
  becomes U+FFFD and NUL padding is deleted; a record broken any other way
  still fails, so the repair cannot hide real damage.
- Two chats open at once shared one runtime view: the model, workspace and
  reasoning a prepared turn resolved were stored in a single host-wide slot, so
  a snapshot or patch frame for one chat could carry the view of whichever chat
  sent last. The views are keyed by session now, and a chat that never prepared
  a turn reads its own record. Pinned by tests/multi_session.rs, which reports
  the first chat's model where the second chat's belongs once they are collapsed
  back into one slot.

- The review call sent its document as a JSON object inside `content`, which
  the SDK reads as text or as parts: every review died with
  `message.content.map is not a function` and no provider request was ever
  made. The document now travels as text, and the end-to-end pin fails without
  this change.

- A turn's opening chunk no longer disappears. Two losses stacked: the
  first publish only seeded the baseline, so a state the client was never
  handed counted as sent, and the patch builder dropped the rows appended
  after a rewritten one — the answer's first row was born in the same publish
  that stamped the reasoning block's duration, so its append never crossed
  the wire and a client printed only the tail of the first word. The attach
  path now seeds the turn runner with the snapshot the client received, and a
  delta always carries the appended tail.

- A transient provider failure no longer ends the turn. The host had no
  retry at all while the SDK runs with `maxRetries: 0`, so a 429 or a 5xx
  surfaced as a failed run; the source retries on its own backoff
  (`provider/retry.ts`: 1-2-4-8-16-32-32-32-64 s, ten attempts).
  `agent::retry` ports that classification and backoff — 408/409/429/5xx
  and transport failures, never another 4xx — and `drain` applies it only
  while nothing has reached the transcript, so a retried step can never
  duplicate output. The sequence owns one notice line replaced in place
  (`Rate limited (429). Retry 1 of 9 in 1s.`), and the wait wakes early
  when the owner stops the run. Key rotation is deliberately not ported
  (one key per provider; design decision, 2026-11-26).

- A provider configured from the catalog reaches the sidecar. The host
  sent the settings provider id while the registry speaks npm families,
  so every catalog provider whose id differs from its family was refused:
  `stepfun-ai` (npm `@ai-sdk/openai-compatible`) answered `unknown
  provider`. `prepare_turn` now resolves the wire key through
  `sidecar_provider_key` — the npm family when the catalog recorded one,
  the configured id otherwise, which keeps hand-configured providers
  working.

- Stopping a run interrupts a running command. The stop flag was read only
  around approvals, questions and the model stream, so a tool that blocked —
  `execute_command` waiting on its child — ran to completion or to its own
  timeout while the turn stayed busy (measured: 6.5 s for a 6 s command).
  The flag now reaches the tool, the process tree is killed where it stands,
  and the result carries `status: "stopped"` with `The command was stopped by
  the user.` The ledger records `cancelled` rather than `completed`, and the
  tool-result pair lands in the conversation, so the next turn reads which
  command was interrupted instead of a finished one. The command also runs on
  a blocking thread now, so a long command no longer stalls an async worker
  for its whole timeout.

- A skill’s description budget is measured in UTF-16 units on both sides.
  The `skills.list` action already read the source’s rule that way while the
  system prompt compared bytes, so a 600-character description in any
  language appeared in the listing and vanished from the prompt.

- Settings writes survive a crash. `atomic_write` staged
  `<name>.<pid>.tmp` with an exclusive create, so a run that died before the
  rename left a name the OS later reassigned to a new process: every write
  then failed with `AlreadyExists` until the file was found by hand. A stale
  temporary is now reclaimed before the create is retried.

- `settings.setup` refuses a payload that names the same provider twice. The
  merge kept the last entry, so the earlier entry's keys vanished while the
  answer still reported a save; the wizard's "Back to LLM providers" branch
  could produce that shape.

- 	eam invites store the instant they end. TeamOperations::create_invite
  handed its lifetime to the store as if it were the expiry, so a live clock
  made every invite expire in 1970 and no join could ever be admitted. The
  hub clock is now added once, where both halves are known.

- The schedule pump runs against the data directory its caller passes
  instead of reading the machine's global one. A test or an embedding that
  passes its own directory to dispatch therefore no longer spawns a pump
  against the real store, where it could claim and fire the owner's
  schedules.

- `session.send` validates an image's bytes before it answers `accepted`.
  The source decodes each payload inside `parseQueuedMessage`; this port only
  checked the field shapes, so a message whose picture was not a PNG, was
  empty or was over 5 MB was accepted and the loss surfaced later as a
  notice. The parser now decodes against the source's 5 MB cap and passes on
  the canonical base64, keeping its tolerance for whitespace.

- `ledger.prune` and `sessions.prune` refuse a duration whose unit is a
  multibyte character instead of unwinding the handler that read it.
  `parse_duration` split the unit off the last byte of the caller's string,
  and `str::split_at` panics when that index falls inside a character
  (`olderThan: "30é"`). The split now takes the last character, so the
  refusal is the source's `Invalid duration …` sentence. Reachable over a
  remote token, because `ledger.prune` accepts one.

- The tool-output spill cap now counts bytes, as its name and documentation
  always claimed. It counted characters against a byte budget, so a command
  emitting multibyte text could write four times the stated 64 MiB ceiling.
  The writer keeps a byte total separate from the character totals the
  notice reports, and cuts on a character boundary.
- `settings.setup` now refuses a remote caller with the credential sentence
  `keys.add` already uses. The wizard writes the same secret store, so
  without the gate a paired remote token could replace any provider's API
  keys through the other door.
- `mcp.manage` refuses `add` and `remove` to a remote caller. A server
  definition is a command the host spawns on its own machine, so a remote
  token could install an arbitrary process that runs at session start.
  `list` stays open to a remote caller.
- The remote TCP listener no longer stops for good on the first failed
  accept. A failed accept (a peer that reset before it was taken, a
  momentary descriptor shortage) ended the accept loop without a message,
  leaving the host running with its remote door closed. The loop now reports
  the failure on stderr, waits 50 ms and keeps listening until shutdown.
- A pairing code is consumed only when the token was minted. Before, the
  code was spent first, so a token-store failure (full disk, unreadable data
  directory) cost the owner the one-time code and the client got an error
  with no way to retry. PairingCodes::redeem_with runs the mint while the
  lock is held and clears the code only on success.
- execute_command spilled overflowing output into the data directory
  root instead of 	ool-output/. The retention sweep that runs when a spill
  closes deletes files older than three days in the directory it was given,
  so a long-running host could age out settings.yaml, the token store and
  the schedules. Spill files now live under 	ool-output/.
- The static file server refuses request paths that name an absolute
  location (`/C:/...`, `//...`). `Path::join` with a drive-prefixed or
  rooted argument discards the base directory on Windows, so such a path
  could read a file outside the bundle. Every segment must now be a plain
  name.

[Unreleased]: https://github.com/m4rs1l/openbutler-daemon/commits/main
[0.0.12]: https://github.com/m4rs1l/openbutler-daemon/releases/tag/v0.0.12
[0.0.11]: https://github.com/m4rs1l/openbutler-daemon/releases/tag/v0.0.11
[0.0.10]: https://github.com/m4rs1l/openbutler-daemon/releases/tag/v0.0.10
[0.0.8]: https://github.com/m4rs1l/openbutler-daemon/compare/v0.0.7...v0.0.8
