#!/usr/bin/env python3
"""Verify all GitHub Actions workflow uses: references are pinned to 40-char SHAs."""
from __future__ import annotations

import pathlib
import re
import sys

USES_RE = re.compile(r"^\s*-?\s*uses:\s*([A-Za-z0-9_.-]+/[A-Za-z0-9_./-]+)@([^\s#]+)")
SHA_RE = re.compile(r"^[0-9a-f]{40}$")


def main() -> int:
    wf_dir = pathlib.Path(".github/workflows")
    if not wf_dir.is_dir():
        print("No .github/workflows directory found.")
        return 0
    errors: list[str] = []
    checked = 0
    for wf in sorted(list(wf_dir.glob("*.yml")) + list(wf_dir.glob("*.yaml"))):
        for lineno, line in enumerate(wf.read_text(encoding="utf-8").splitlines(), 1):
            m = USES_RE.match(line)
            if not m:
                continue
            checked += 1
            action, ref = m.group(1), m.group(2)
            if not SHA_RE.match(ref):
                errors.append(f"{wf}:{lineno}: unpinned action {action}@{ref}")
    if errors:
        for err in errors:
            print(err, file=sys.stderr)
        return 1
    print(f"OK: {checked} workflow action reference(s) pinned to full 40-char SHAs.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
