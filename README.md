# OpenButler Daemon

> [!WARNING]
> **Pre-release: not ready for use.** The OpenButler ecosystem is not
> ready yet. The product is not usable in its current state, and no
> feature is guaranteed to work. Work on a stable release is in
> progress, and it will be published soon.

The daemon behind [OpenButler](https://github.com/m4rs1l/openbutler): an
always-on process that holds sessions, runs the agent loop, executes tool
calls and owns every permission decision. Clients attach to it and render
the state it hands back; they decide nothing themselves.

This repository ships the binary and its installers. The product
description and the one-command install of the daemon and CLI together
live in the [umbrella repository](https://github.com/m4rs1l/openbutler).

Status: pre-release; the wire may still change.

## Install

Linux or macOS (x86_64 or arm64):

```sh
curl -fsSL https://raw.githubusercontent.com/m4rs1l/openbutler-daemon/main/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/m4rs1l/openbutler-daemon/main/install.ps1 | iex
```

The installer verifies the archive against `SHA256SUMS`, unpacks the daemon
with its bundled Node runtime into `~/.openbutler/bin`, checks the binary
reports the requested version, and adds the directory to `PATH`. Re-running
is a no-op. `--version`, `--prefix`, `--no-modify-path`, `--quiet`,
`--native` and `--docker` adjust the defaults; the archive carries
everything - no Node install is required on the target machine.

The execution boundary is recorded once in `<data-dir>/install-shape`:
docker (the agent's own computer — one container per account), the
platform's OS-native protection layer where one exists (bubblewrap,
Seatbelt, MXC), or an approval gate. The label never claims a
protection it does not have.

## Reference

Run: `openbutlerd run [--listen <addr:port>]`. The host binds its
pinned local door `127.0.0.1:8317` by default; `--listen` moves it (loopback
and `100.64.0.0/10` only) and `--no-listen` refuses it for one run. Local
commands reach the daemon over its named pipe.

Environment: `OPENBUTLER_DATA_DIR`, `OPENBUTLER_NODE`, `OPENBUTLER_SIDECAR`,
`OPENBUTLER_LOG_LEVEL`, `OPENBUTLER_KEYS_BACKEND` (`native` | `file`).

HTTP: `POST /api/login` (session token), `POST /api/{action}` (the
envelope; `404` unknown name, `409` streaming belongs on `/ws`, `403`
permission, `429` pace), `GET /api/actions`, `GET /api/health`. Five
actions stay local because they touch the machine itself: `admin.create`,
`logs.tail`, `settings.set-listen`, `sessions.prune`, `stop`.

## Develop

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

CI runs this gate on Linux, Windows and macOS and refuses to publish a
release while it is red. Rust 1.99.1 is pinned by `rust-toolchain.toml`;
building the sidecar from source wants Node 22 (release archives bundle
one). The suite carries the memory budget as an executable constraint: an
idle daemon must stay under 32 MiB. Every behavioural change lands with a
test that fails without it - see CONTRIBUTING.md, including the CLA and
the DCO sign-off. The remote executor contract (`job.*` wire frames and
origin routing) and the origin-side runner (`openbutler executor start`) both
ship in this repository.

| Tier | Platform | Artefacts | Autostart |
|---|---|---|---|
| 1 | Windows x86_64 | `windows-amd64` | Run key |
| 1 | Linux x86_64 / arm64 | `linux-amd64`, `linux-arm64` | systemd user unit |
| 1 | macOS arm64 / x86_64 | `darwin-arm64`, `darwin-amd64` | launchd LaunchAgent |

Tier 1 means CI compiles, lints and tests the target on every push.
Anything else is unsupported until it earns a row.

## Security

The boundary is the operating system's - the agent's container, the
platform's OS-native protection layer, or an approval prompt, chosen at
install - not a path check; the
application's own data directory is refused to every tool at runtime, and
the docker socket lives only in the control plane. Not a cloud service and
no TLS termination: run it behind loopback or a tailnet, or in front of a
TLS proxy. Report vulnerabilities through private vulnerability reporting
(see SECURITY.md).

## License

Apache License 2.0 - see [LICENSE](LICENSE).

---

Built with ❤️ and patience (mostly...) by M4rs1l.
