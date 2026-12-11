# Contributing

## The gate

Nothing lands unless the whole gate passes on the exact tree that is pushed:

```sh
(cd sidecar && npm ci && npm run build)
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

CI runs the same sequence on every push (`ci.yml`: lint, tests on Ubuntu and
Windows, a release build with the sidecar bundle), and the release workflow
refuses to publish while it is red (`verify` runs before every build job). A
tag is only cut from a tree that passed the gate.

## Review before it leaves

Every change is read again in full against its objective before it is
committed: the diff itself, the tests that pin it, and the real output of the
lane it touches. A change that has not been reviewed this way is not finished.

## Commits and releases

Conventional Commits, one logical change per commit, written about the change
itself rather than about the conversation that produced it. The tag carries the
workspace version; the release refuses to publish when it does not.

The release body is the `CHANGELOG.md` section for that version: run
`scripts/changelog-release.sh <version>` before tagging so the Unreleased
entries move under a version heading. A tag without that section fails the
release instead of publishing an empty body.

## Contributor License Agreement

Every contributor signs the [Contributor License Agreement](CLA.md) before
their first pull request merges: comment
`I have read the CLA Document and I hereby sign the CLA` on the pull
request. The CLA Assistant workflow (`.github/workflows/cla.yml`) records
the signature in `signatures/version1/cla.json` on the `cla-signatures`
branch and posts its check on the pull request; branch protection requires
that check, so an unsigned contribution cannot merge. A substantive change
to the agreement moves the signatures to a new version path so contributors
sign the new text. The CLA grants the copyright and patent licenses under
which the project may use a contribution — under the Apache License,
Version 2.0, and under other terms m4rs1l may license the project under
later — and records the contributor's representation that they hold the
rights they grant. Allowlisted maintainers and bots (see the workflow) do
not sign.
