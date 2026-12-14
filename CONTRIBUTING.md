# Contributing

## The gate

Nothing lands unless the whole gate passes on the exact tree that is pushed:

```sh
(cd sidecar && npm ci && npm run build)
cargo fmt --all --check
python3 scripts/check_sizes.py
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

## Local setup

Hooks (once per clone):

```sh
git config core.hooksPath .githooks
```

The pre-commit hook runs `rustfmt --check` on staged `.rs` files only,
the commit-msg hook requires the DCO sign-off below (merge commits are
exempt), and the pre-push hook refuses a `path` dependency on
`openbutler-protocol`: the tracked tree must build from a clean clone.

Tests use the native OS credential store by default. On a headless
host without one, run the suite with the file backend (CI sets this in
the workflows):

```sh
OPENBUTLER_KEYS_BACKEND=file cargo test
```

Developing against an unpublished protocol change: push the protocol
commit and bump the `rev` pin in `Cargo.toml` (any pushed commit works;
no release needed), or keep the checkout local with an untracked
override:

```toml
# .cargo/config.toml (gitignored, never commit)
paths = ["../openbutler-protocol"]
```

## Sign-off: the Developer Certificate of Origin

Every commit in this repository is created with `git commit -s`. The flag
appends a `Signed-off-by: Name <email>` line to the commit message. The
line is a legal certification under the Developer Certificate of Origin,
version 1.1 (canonical source: <https://developercertificate.org/>,
reproduced verbatim below), and it records the contributor's agreement
that the contribution is licensed under the Apache License, Version 2.0
(see [LICENSE](LICENSE)).

A commit without the sign-off line does not land: review rejects it, and
the DCO check on the pull request must be green. The CI `dco` job walks
the pushed or pull-request range (`scripts/check_dco.py`) and fails on
any non-merge commit in it without the trailer; history from before
the job existed is not rewritten, so only new ranges are judged.

```text
Developer Certificate of Origin
Version 1.1

Copyright (C) 2004, 2006 The Linux Foundation and its contributors.

Everyone is permitted to copy and distribute verbatim copies of this
license document, but changing it is not allowed.


Developer's Certificate of Origin 1.1

By making a contribution to this project, I certify that:

(a) The contribution was created in whole or in part by me and I
    have the right to submit it under the open source license
    indicated in the file; or

(b) The contribution is based upon previous work that, to the best
    of my knowledge, is covered under an appropriate open source
    license and I have the right under that license to submit that
    work with modifications, whether created in whole or in part
    by me, under the same open source license (unless I am
    permitted to submit under a different license), as indicated
    in the file; or

(c) The contribution was provided directly to me by some other
    person who certified (a), (b) or (c) and I have not modified
    it.

(d) I understand and agree that this project and the contribution
    are public and that a record of the contribution (including all
    personal information I submit with it, including my sign-off) is
    maintained indefinitely and may be redistributed consistent with
    this project or the open source license(s) involved.
```
