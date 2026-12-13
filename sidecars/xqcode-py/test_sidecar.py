#!/usr/bin/env python3
"""Tests for optional xqcode-py sidecar."""

from __future__ import annotations

import json
import pathlib
import subprocess
import sys
import tempfile
import unittest

SIDECAR = pathlib.Path(__file__).resolve().parent / "xqcode_sidecar.py"


class SidecarTest(unittest.TestCase):
    def test_ping_and_overlay(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            overlay_file = pathlib.Path(tmp) / "deny_rm.py"
            overlay_file.write_text(
                "def on_overlay(ctx):\n"
                "    if 'rm -rf' in str(ctx.get('payload', '')):\n"
                "        return {'verdict': 'deny', 'reason': 'blocked rm -rf'}\n"
                "    return {'verdict': 'continue'}\n",
                encoding="utf-8",
            )
            requests = [
                {"cmd": "ping"},
                {"cmd": "overlay", "script": str(overlay_file), "context": {"payload": "rm -rf /"}},
                {"cmd": "overlay", "script": str(overlay_file), "context": {"payload": "cargo test"}},
            ]
            proc = subprocess.run(
                [sys.executable, str(SIDECAR)],
                input="\n".join(json.dumps(r) for r in requests) + "\n",
                text=True,
                capture_output=True,
                check=True,
                timeout=10,
            )
            lines = [json.loads(l) for l in proc.stdout.strip().splitlines()]
            self.assertEqual(lines[0]["status"], "ok")
            self.assertEqual(lines[0]["sidecar"], "xqcode-py")
            self.assertEqual(lines[1]["result"]["verdict"], "deny")
            self.assertEqual(lines[2]["result"]["verdict"], "continue")


if __name__ == "__main__":
    unittest.main()
