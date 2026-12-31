#!/usr/bin/env python3
# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0
"""Fail when a tracked file contains a workstation-specific identifier.

The needles are assembled at runtime so this file does not contain them.
"""

from __future__ import annotations

import os
import subprocess
import sys


def _needle(*parts: str) -> str:
    return "".join(parts)


NEEDLES = (
    _needle("/home/", "manuel"),
    _needle("ms", "02"),
    _needle("192.168.", "1."),
)


def _file_text(path: str) -> str:
    return open(path, "rb").read().decode("utf-8", errors="replace")


def main() -> int:
    listed = subprocess.check_output(["git", "ls-files", "-z"])
    paths = [os.fsdecode(path) for path in listed.split(b"\0") if path]
    failed = False
    for path in paths:
        text = os.readlink(path) if os.path.islink(path) else _file_text(path)
        for needle in NEEDLES:
            if needle in text:
                print(f"{path}: tracked file contains a local-only identifier", file=sys.stderr)
                failed = True
                break
    if failed:
        return 1
    print(f"checked {len(paths)} tracked files")
    return 0


if __name__ == "__main__":
    sys.exit(main())
