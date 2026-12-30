# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0
"""The tracked tree has no workstation-specific identifiers."""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def test_tracked_files_have_no_local_identifiers() -> None:
    completed = subprocess.run(
        [sys.executable, str(ROOT / ".github" / "scripts" / "check-local-identifiers.py")],
        cwd=ROOT,
        check=False,
        capture_output=True,
        text=True,
    )
    assert completed.returncode == 0, completed.stderr
    assert "checked" in completed.stdout
