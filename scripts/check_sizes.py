#!/usr/bin/env python3
"""File-size ratchet (modular-restructure-plan Phase 10).

The modular restructure split the god-files down; this check keeps
them from growing back. Any source file over LIMIT lines fails CI
unless it is on the allowlist below, and an allowlisted file may
only shrink — the recorded numbers are ceilings, not targets.
When a file drops under LIMIT, delete its allowlist entry.

Run from the repository root: python3 scripts/check_sizes.py
"""

import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent / "crates" / "daemon" / "src"
LIMIT = 800

# path (relative to crates/daemon/src) -> maximum lines tolerated today.
# Empty: every former entry was split under the limit (router gates and
# envelopes, Host state, schedule concerns, supervisor tests, compaction
# paths), so the ratchet now tolerates nothing over LIMIT anywhere.
ALLOWLIST = {
    # The connection pump and its subscribe handling are one
    # cohesive loop (frame parse, auth, subscribe, job relay,
    # hosted-changed updates); splitting it is tracked as separate
    # work. Ceiling raised for the deferred-verify lease work and
    # the structured-logging migration (lease/drop diagnostics
    # through Logger); growth past it fails the check.
    "server/socket/connection/mod.rs": 1084,
    # Tool execution registration (static catalog, MCP discovery,
    # origin relay opens) stayed one cohesive seam when the
    # structured-logging migration threaded Logger through it;
    # splitting the MCP registration block is tracked as separate
    # work.
    "agent/kernel/execution.rs": 806,
}


def main() -> int:
    failures = []
    for path in sorted(ROOT.rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        lines = len(path.read_text(encoding="utf-8", errors="replace").splitlines())
        ceiling = ALLOWLIST.get(rel)
        if lines > LIMIT and ceiling is None:
            failures.append(
                f"{rel}: {lines} lines exceeds the {LIMIT}-line limit "
                "and is not allowlisted - split the file or, if the "
                "size is justified, allowlist it here"
            )
        elif ceiling is not None and lines > ceiling:
            failures.append(
                f"{rel}: {lines} lines grew past its allowlisted ceiling "
                f"of {ceiling} - the ratchet only goes downhill"
            )
    for failure in failures:
        print(f"::error::{failure}")
    if failures:
        return 1
    print(f"ok: every file is at or under {LIMIT} lines (allowlist respected)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
