# openbutler-daemon

The OpenButler host. One background process that owns sessions, the agent
loop, tool execution, scheduling, teams and the local data store. Clients
connect over a newline-delimited JSON frame protocol and render the state it
hands them; every rule, decision and computation lives here, so a client
never re-implements one.

Status: pre-release. The host serves the full action set its CLI consumes and
an integration suite drives the real binary. The wire may still change —
embedders pin a git revision of `openbutler-protocol`.

## Install

Linux or macOS (x86_64 or arm64):

```sh
curl -fsSL https://raw.githubusercontent.com/m4rs1l/openbutler-daemon/main/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/m4rs1l/openbutler-daemon/main/install.ps1 | iex
```

The installer downloads the release archive for this platform, verifies it
against `SHA256SUMS`, unpacks the daemon with its sidecar and Node runtime into
`~/.openbutler/bin` (or `%USERPROFILE%\.openbutler\bin`), checks that the binary
reports the requested version, writes a marker so a second run is a no-op, and
adds the directory to `PATH` unless told otherwise.

Install shapes and the execution boundary: the plain `install.sh` above runs
tools on the host behind the approval gate; the docker shape (primary) runs
each account''s tools in its own agent container - `host=container` names that
container, and a host without an engine answers the fixed "not available on
this host yet" sentence instead of claiming a sandbox it does not have. The
docker socket itself lives only in the control plane (`openbutlerd supervise`
on `127.0.0.1:8318`); the daemon reaches it through a loopback RPC whose
payloads are validated (no privileged mode, mounts confined to the account''s
`sandbox/<account>/` tree, the state directory never mounted, network off
unless a domain allowlist is configured).

Per-platform boundary for the plain `install.sh` (auto-detected once at
install, recorded in `<data-dir>/install-shape`, never re-probed):

| Platform | Boundary |
|---|---|
| Linux | bubblewrap (`bwrap`) when installed |
| macOS | Seatbelt (`sandbox-exec`, built in) |
| Windows 11 24H2+ | MXC Execution Containers |
| anything else | approval gate - the label says `approval required`, never `sandboxed` |

`--native` / `-Shape` override the choice at install time; at runtime every
decision reads the marker, and a native or approval install never offers the
`container` host at all.

Sharing a whole drive or the user's home folder with the agent is a
decision worth stating once: the attach answer carries the warning
(`rootWarning`) while the root is unacknowledged, and
`workspace.acknowledge-root` stamps the record once per root. The
warning informs and never blocks - the session attaches either way.

The outside whitelist (`trustedPaths`, written through
`settings.set-trusted-paths`) is an exception list for the outside
layer only: a shell call whose every outside target sits on the list
skips the prompt. It never carries the boundary - the state directory
still refuses, an unlisted path still asks, and an empty list is the
default behaviour.

| Flag | Effect |
|---|---|
| `--version <x.y.z>` | install a specific release instead of the latest |
| `--prefix <dir>` | install under `<dir>` instead of `~/.openbutler` |
| `--no-modify-path` | leave shell profiles and the user `PATH` alone |
| `--quiet` | no progress bar, no decoration |

The archive carries everything the host needs at run time: `openbutlerd`,
`sidecar/dist/` and `node/`. No Node installation is required on the target
machine; building from source is the only path that wants one.

## Architecture

| Part | Responsibility |
|---|---|
| `crates/daemon` | The binary and its library: the local IPC door, the remote listener (WebSocket and HTTP), dispatch, the turn loop, the tool pipeline, settings and their transaction, the session store, the ledger, scheduling, and teams. |
| `sidecar/` | A Node process that performs model calls with the AI SDK (`ai@7.0.173` plus twelve `@ai-sdk/*` provider packages, all pinned). Stateless: it translates between the door protocol and one provider call. |
| `openbutler-protocol` | Wire types, frame codec and conformance vectors — a separate repository, consumed here as a git dependency pinned by revision. |

The host never speaks to a provider itself. It hands the sidecar one call and
consumes its event stream (`text-delta`, `reasoning-delta`, `tool-call`,
`usage`, `finish`, `error`). The sidecar runs the SDK with its own loop
disabled (`stopWhen: isStepCount(1)`), so a tool call comes back to the host,
which executes it, records it and issues the next call. Retry, key handling,
approvals and every other policy decision stay in the host; the SDK makes
exactly one request per call.

## Requirements

- Rust 1.99.1, pinned by `rust-toolchain.toml` with `rustfmt` and `clippy`
- Node.js for the sidecar when building from source; the release archives
  bundle one and the host finds it beside itself (`OPENBUTLER_NODE` overrides
  both)
- Windows, Linux or macOS

### Platform support

| Tier | Platform | Artefacts | Autostart | Install |
|---|---|---|---|---|
| 1 | Windows x86_64 | `windows-amd64` | Run key | `install.ps1` |
| 1 | Linux x86_64 / arm64 | `linux-amd64`, `linux-arm64` | systemd user unit | `install.sh` |
| 1 | macOS arm64 / x86_64 | `darwin-arm64`, `darwin-amd64` | launchd LaunchAgent | `install.sh` |

Tier 1 means CI compiles, lints and tests the target on every push, the
release workflow publishes an archive for it, and its platform trap doors
(signals, path model, autostart) are covered by tests. Everything else is
unsupported until it earns a row here.

## Build and run

```sh
cargo build --release
./target/release/openbutlerd run                            # local IPC only
./target/release/openbutlerd run --listen 100.64.0.1:45280  # remote clients: /ws and /api
```

`run` accepts:

| Flag | Effect |
|---|---|
| `--listen <addr:port>` | Serve remote clients on that address: the WebSocket door at `/ws` and the HTTP API under `/api`. Only loopback and the tailnet range (`100.64.0.0/10`) are accepted. |

The data directory holds settings, secrets, sessions and `openbutler.db`; it is
created on first start.

| Variable | Effect |
|---|---|
| `OPENBUTLER_DATA_DIR` | Overrides the data directory (default: the platform's application data directory). |
| `OPENBUTLER_NODE` | Node binary for the sidecar (default `node`). |
| `OPENBUTLER_SIDECAR` | Sidecar script (default: `sidecar/dist/entry.js` beside the binary, falling back to `sidecar/src/entry.mjs` in a checkout). |
| `OPENBUTLER_LOG_LEVEL` | `error`, `warn`, `info` (default) or `debug`. |
| `OPENBUTLER_KEYS_BACKEND` | `native` (default: the platform credential store) or `file` (the legacy `config.yaml`; also the migration skip switch). |

## Remote clients

One contract, three transports. Every transport carries the same request and
response envelopes (`DaemonRequest` and `DaemonResponse` from
`openbutler-protocol`), and one dispatcher answers all of them, so the action
catalog decides what a caller may run - never the transport. One JSON object
is one frame; the socket door delimits frames with a newline.

| Transport | Identity | For |
|---|---|---|
| Named pipe (Windows) or Unix socket | The operating system | The official CLI on the same machine |
| `GET /ws` upgrade on the listen address | First frame `login`, then `auth` with the session token | Clients that need live frames (`attach`), including the CLI over the network |
| `POST /api/{action}` on the listen address | `Authorization: Bearer <token>` | Anything that speaks HTTP: `curl`, a script, an Electron or TV client |

Every `attach` success carries the session's workspace view beside the
snapshot (`workspace: {id, host, kind, root}`), and every tool call
accepts an optional `host` parameter (`client` or `container`) whose
default comes from that workspace — the override direction is only
toward `container`.

The listen address also answers:

| Route | Answer |
|---|---|
| `POST /api/login` | `{deviceId, token, expiresAt}` for any enabled account, through the same session store, attempt lock and device limit the framed door uses |
| `POST /api/{action}` | The action's envelope; `404` for a name the catalog does not declare; `409` for a streaming action, which belongs on `/ws`; a refusal envelope carries its class in the status — `403` permission and scope, `429` pace, `404` missing target, `409` conflict, `400` anything else the dispatch refuses |
| `GET /api/actions` | The catalog: name, exposure, whether it mutates, whether it is view-only, whether it streams |
| `GET /api/health` | Readiness (`200`/`503`) plus `protocolVersion` and `buildId` |

Five actions are local only because they touch the host machine itself:
`admin.create`, `logs.tail`, `settings.set-listen`, `sessions.prune` and
`stop`. `mcp.manage` permits remote `list` but keeps `add`/`remove` local; the
public catalog publishes these per-command authorities. A remote caller gets
the same sentence the socket door gives.

```sh
# A session token.
token=$(curl -s -X POST http://100.64.0.1:45280/api/login \
  -H 'Content-Type: application/json' \
  -d '{"username":"owner","password":"..."}' | jq -r .token)

# Any catalogued action, with the envelope the framed door carries.
curl -s -X POST http://100.64.0.1:45280/api/status \
  -H "Authorization: Bearer $token"

# The surface itself.
curl -s http://100.64.0.1:45280/api/actions | jq '.[].name'
```

The daemon does not terminate TLS. Exposing it beyond loopback and the
tailnet needs a TLS proxy in front of it.

## Tests and gates

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

CI runs the first two on Linux and Windows, and the suite on Linux, Windows
and macOS. The suite carries the memory budget as an executable constraint: an idle daemon must
stay under 32 MiB (measured baseline 8.5 MiB against an architecture target of
20 MiB), and a change that breaks it fails the build.

## Backups

`openbutler backup` asks the host for a consistent snapshot of the data
directory under `<data-dir>/backups/<timestamp>/`. The store is copied with
SQLite's `VACUUM INTO` and verified with `PRAGMA integrity_check`; the rest
of the directory copies byte-for-byte, without `logs/`, sockets or the
`-wal`/`-shm` companions. Restore is manual on purpose: stop the host, then
replace the data directory with the snapshot's contents.

## Design rules

- **The host is the authority.** A client sends requests and renders the
  finished state it gets back, including the screen lines for the surfaces the
  CLI prints. Nothing is computed twice.
- **One turn at a time per session.** A message is persisted before the model
  is asked and the settlement save is forced, so a crash cannot orphan a
  transcript.
- **Stopping means stopping.** A stop reaches a running command, kills its
  process tree and leaves the pair in the conversation; the next turn reads
  what was interrupted instead of a finished command.
- **The wire is a contract, not a convenience.** Types live in
  `openbutler-protocol` with conformance vectors; a wire change updates the
  vectors, the pinned revision and both consumers together.
- **The application's own data is closed to tools.** The self-protected
  state set is computed at runtime from the data directory — never
  hardcoded — and refused on every file path, shell argument and cwd;
  no root, whitelist entry or approval mode contains it. The check is
  canonicalize-then-compare: a transitional layer, not a boundary, and
  handle-based verification (open first, verify the handle) is its
  closure criterion.
- **Keys leave the filesystem.** `settings.yaml` never carries a key;
  provider keys live in the platform credential store (Windows
  Credential Manager, macOS Keychain, Linux Secret Service) behind one
  `KeyStore` trait, with the legacy `config.yaml` document kept as the
  migration source and as the `OPENBUTLER_KEYS_BACKEND=file` escape
  hatch for hosts without a secret service. Account creation, host
  logs, listen changes, session pruning, process stop and MCP server
  writes stay local; a signed-in remote admin may manage provider keys
  and setup.
- **Durability is explicit.** Settings writes commit as a journaled pair,
  session records use per-session locks, unique flushed temp files, atomic
  rename and baseline merges, and the ledger is write-ahead in `openbutler.db`.
- **No `unwrap`, no `expect`, no `unsafe`** in library code. The workspace
  lint policy enforces it; review is not the gate.

## Repository conventions

- Every behavioural change lands with a test that fails without it.
- Formatting, clippy (`-D warnings`) and the suite pass before a commit.
- Commit messages describe the change technically.
- The internal design notes are working material and are not part of this
  repository.

## License

Apache License 2.0 — see [LICENSE](LICENSE).
