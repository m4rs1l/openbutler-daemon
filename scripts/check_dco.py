#!/usr/bin/env python3
"""DCO range check (see CONTRIBUTING.md, "Sign-off").

Every non-merge commit in ``base..head`` must carry a
``Signed-off-by:`` trailer — the record that it was created with
``git commit -s`` and certifies the Developer Certificate of Origin
1.1. Merge commits are exempt, mirroring ``.githooks/commit-msg``.
History from before this check existed is not rewritten or judged:
only the pushed or pull-request range is walked.

Run from the repository root: python3 scripts/check_dco.py <base> <head>
"""

import subprocess
import sys


def git_output(*args: str) -> str:
    return subprocess.check_output(["git", *args], text=True, errors="replace")


def commit_subject(sha: str) -> str:
    return git_output("log", "-1", "--format=%s", sha).strip()


def is_merge(sha: str) -> bool:
    parents = git_output("log", "-1", "--format=%P", sha).split()
    return len(parents) > 1


def has_sign_off(sha: str) -> bool:
    message = git_output("log", "-1", "--format=%B", sha)
    return any(line.startswith("Signed-off-by:") for line in message.splitlines())


def main() -> int:
    if len(sys.argv) != 3:
        print("usage: python3 scripts/check_dco.py <base> <head>", file=sys.stderr)
        return 2
    base, head = sys.argv[1], sys.argv[2]
    commits = [
        line.strip()
        for line in git_output("rev-list", "--reverse", f"{base}..{head}").splitlines()
        if line.strip()
    ]
    failures = []
    checked = 0
    for sha in commits:
        if is_merge(sha):
            continue
        checked += 1
        if not has_sign_off(sha):
            failures.append(
                f"{sha[:12]} ({commit_subject(sha)}): missing Signed-off-by trailer"
                " - recreate with git commit -s"
            )
    for failure in failures:
        print(f"::error::{failure}")
    if failures:
        return 1
    print(f"ok: {checked} non-merge commit(s) in {base}..{head} carry Signed-off-by")
    return 0


if __name__ == "__main__":
    sys.exit(main())
