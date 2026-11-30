# Security policy

## Reporting a vulnerability

Report suspected vulnerabilities privately: GitHub's private vulnerability
reporting for this repository when it is enabled (Security → Report a
vulnerability), otherwise through the maintainer's GitHub profile. Do not
open a public issue. Include the affected component, a reproduction, and
the impact you expect; reports are acknowledged, and fixes and disclosure
timing are coordinated from there.

## Scope and trust model

The daemon is the trust boundary. It owns the account store, device
sessions, the provider-key secret document (never `settings.yaml`), the
sign-in throttle, the per-connection request pace, and the local-only
action list that keeps machine concerns on the machine. The remote
surfaces are the WebSocket door and the HTTP door (`/api/*`, `/metrics`),
each behind a signed-in device session; `GET /api/health` and
`GET /api/actions` are the only unauthenticated reads. The protocol crate
shapes messages and decides nothing.

## Supported versions

Fixes land on the main branch of this repository; releases are cut from
tagged commits. The wire version moves only with a protocol major bump
(see the protocol repository's README).

## Supply chain

`cargo deny check` runs in CI against `deny.toml` in this repository:
advisories from the rustsec database, an explicit license allow-list, no
version wildcards, and dependency sources pinned to the crates.io registry
and the protocol repository this workspace consumes by revision.

## Known items

- `RUSTSEC-2026-0543` (chrono is unmaintained): ignored in `deny.toml`
  with the reason recorded there. Chrono is used for date parsing and
  formatting only; migrating to a maintained successor is an open item.
