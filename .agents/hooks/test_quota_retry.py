#!/usr/bin/env python3
"""Unit, invariant, and end-to-end tests for .agents/hooks/quota_retry.py."""

from __future__ import annotations

import datetime as dt
import json
import os
import pathlib
import random
import subprocess
import sys
import tempfile
import unittest

HOOKS_DIR = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HOOKS_DIR))

import quota_retry  # noqa: E402

ALLOWED_STOP_OUTPUT_KEYS = frozenset({"decision", "reason"})


class QuotaRetryTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.artifact_dir = pathlib.Path(self.tmpdir.name)
        self._orig_env = {k: os.environ.get(k) for k in list(os.environ) if k.startswith("XQCODE_RETRY_")}
        for k in list(self._orig_env):
            os.environ.pop(k, None)

    def tearDown(self) -> None:
        for k in list(os.environ):
            if k.startswith("XQCODE_RETRY_"):
                os.environ.pop(k, None)
        for k, v in self._orig_env.items():
            if v is not None:
                os.environ[k] = v
        self.tmpdir.cleanup()

    def _payload(self, reason: str = "ERROR", error: str = "", conv_id: str = "conv-1") -> dict:
        return {
            "conversationId": conv_id,
            "artifactDirectoryPath": str(self.artifact_dir),
            "terminationReason": reason,
            "error": error,
            "continuationActive": False,
            "executionNum": 1,
        }

    def test_detects_provider_usage_limits(self) -> None:
        retryable = [
            "HTTP 429 Too Many Requests: rate limit exceeded",
            "grpc status RESOURCE_EXHAUSTED: Quota exceeded for model",
            "529 overloaded_error: Anthropic servers temporarily overloaded",
            "You have hit your 5-hour usage limit. Resets in 2m 10s.",
            "RateLimitError: exceeded your current quota, try again in 30 seconds",
            "Model capacity exhausted; requests per minute limit reached",
            "Out of quota for workspace tier; retry-after: 25",
        ]
        for msg in retryable:
            with self.subTest(msg=msg):
                self.assertTrue(quota_retry.is_usage_limit_error(msg))

    def test_rejects_permanent_and_non_quota_errors(self) -> None:
        non_retryable = [
            "",
            "401 Unauthorized: invalid API key",
            "HTTP 403 Forbidden: permission denied on quota endpoint",
            "Token expired or revoked; please sign in again",
            "Account suspended due to policy violation",
            "Billing not enabled on this project",
            "SyntaxError: unexpected EOF while parsing",
            "command exited with status 1: cargo test failed",
        ]
        for msg in non_retryable:
            with self.subTest(msg=msg):
                self.assertFalse(quota_retry.is_usage_limit_error(msg))

    def test_parses_retry_after_durations_and_timestamps(self) -> None:
        self.assertAlmostEqual(quota_retry.parse_retry_after_seconds("Retry-After: 45"), 45.0)
        self.assertAlmostEqual(quota_retry.parse_retry_after_seconds("Retry-After: 500ms"), 0.5)
        self.assertAlmostEqual(quota_retry.parse_retry_after_seconds("Retry-After: 250 milliseconds"), 0.25)
        self.assertAlmostEqual(quota_retry.parse_retry_after_seconds("retry-after: 2m"), 120.0)
        self.assertAlmostEqual(quota_retry.parse_retry_after_seconds("Please try again in 1m 30s."), 90.0)
        self.assertAlmostEqual(quota_retry.parse_retry_after_seconds("Please try again in 1m30s."), 90.0)
        self.assertAlmostEqual(quota_retry.parse_retry_after_seconds("Try again in 500ms"), 0.5)
        self.assertAlmostEqual(quota_retry.parse_retry_after_seconds("Limit resets in 2h 15m"), 8100.0)
        self.assertAlmostEqual(quota_retry.parse_retry_after_seconds("Limit resets in 2h15m"), 8100.0)

        now_ts = dt.datetime(2026, 12, 13, 5, 20, 0, tzinfo=dt.timezone.utc).timestamp()
        parsed = quota_retry.parse_retry_after_seconds(
            "Quota resets at 2026-12-13T05:22:30Z", now_ts=now_ts
        )
        self.assertAlmostEqual(parsed, 150.0)
        self.assertIsNone(quota_retry.parse_retry_after_seconds("429 Too Many Requests"))

    def test_bounded_attempts_and_exponential_backoff(self) -> None:
        os.environ["XQCODE_RETRY_MAX_ATTEMPTS"] = "3"
        os.environ["XQCODE_RETRY_BASE_SECS"] = "10"
        os.environ["XQCODE_RETRY_JITTER_RATIO"] = "0"

        sleeps: list[float] = []
        now = [1000.0]

        for expected_wait in (10.0, 20.0, 40.0):
            res = quota_retry.handle_stop_event(
                self._payload("ERROR", "HTTP 429 rate limit exceeded"),
                sleep_fn=sleeps.append,
                now_fn=lambda: now[0],
            )
            self.assertEqual(res["decision"], "continue")
            self.assertTrue(set(res.keys()).issubset(ALLOWED_STOP_OUTPUT_KEYS))
            now[0] += expected_wait

        # 4th consecutive failure must stop cleanly (no infinite retry loop).
        res4 = quota_retry.handle_stop_event(
            self._payload("ERROR", "HTTP 429 rate limit exceeded"),
            sleep_fn=sleeps.append,
            now_fn=lambda: now[0],
        )
        self.assertEqual(res4, {"decision": "stop"})
        self.assertEqual(sleeps, [10.0, 20.0, 40.0])

    def test_clean_completion_and_cancel_reset_streak(self) -> None:
        os.environ["XQCODE_RETRY_MAX_ATTEMPTS"] = "2"
        os.environ["XQCODE_RETRY_JITTER_RATIO"] = "0"
        sleeps: list[float] = []

        # Burn 2 retries.
        for _ in range(2):
            res = quota_retry.handle_stop_event(
                self._payload("ERROR", "RESOURCE_EXHAUSTED"),
                sleep_fn=sleeps.append,
                now_fn=lambda: 2000.0,
            )
            self.assertEqual(res["decision"], "continue")

        # Clean turn resets streak.
        clean = quota_retry.handle_stop_event(
            self._payload("NO_TOOL_CALL", ""),
            sleep_fn=sleeps.append,
            now_fn=lambda: 2050.0,
        )
        self.assertEqual(clean, {"decision": "stop"})

        # Next 429 gets a fresh retry budget.
        fresh = quota_retry.handle_stop_event(
            self._payload("ERROR", "429 Too Many Requests"),
            sleep_fn=sleeps.append,
            now_fn=lambda: 2100.0,
        )
        self.assertEqual(fresh["decision"], "continue")

        # Explicit user cancel never retries and resets streak.
        canceled = quota_retry.handle_stop_event(
            self._payload("USER_CANCELED", "429 Too Many Requests"),
            sleep_fn=sleeps.append,
            now_fn=lambda: 2110.0,
        )
        self.assertEqual(canceled, {"decision": "stop"})

    def test_defers_cleanly_when_reset_exceeds_max_wait(self) -> None:
        os.environ["XQCODE_RETRY_MAX_WAIT_SECS"] = "120"
        sleeps: list[float] = []
        res = quota_retry.handle_stop_event(
            self._payload("ERROR", "You hit your 5-hour usage limit. Resets in 3h 10m."),
            sleep_fn=sleeps.append,
            now_fn=lambda: 5000.0,
        )
        self.assertEqual(res, {"decision": "stop"})
        self.assertEqual(sleeps, [])
        state = quota_retry.load_state(self.artifact_dir / "scratch" / ".quota_retry_state.json")
        self.assertIn("deferredResumeAt", state["conv-1"])

    def test_property_strict_protojson_and_zero_infinite_loops(self) -> None:
        """Randomized 500-step invariant test across conversations and error types."""
        os.environ["XQCODE_RETRY_MAX_ATTEMPTS"] = "4"
        os.environ["XQCODE_RETRY_BASE_SECS"] = "5"
        os.environ["XQCODE_RETRY_MAX_WAIT_SECS"] = "200"

        rng = random.Random(1337)
        reasons = [
            "ERROR",
            "NO_TOOL_CALL",
            "USER_CANCELED",
            "MAX_INVOCATIONS",
            "MAX_TOKEN_BUDGET_EXCEEDED",
            "TERMINAL_CUSTOM_HOOK",
        ]
        errors = [
            "",
            "429 Too Many Requests",
            "RESOURCE_EXHAUSTED: retry-after: 12",
            "529 overloaded_error",
            "Usage limit reached. Resets in 4h.",
            "401 Unauthorized: rate limit check failed",
            "ordinary build failure",
        ]
        streaks: dict[str, int] = {}
        now = 10_000.0

        for _ in range(500):
            conv = f"conv-{rng.randint(1, 5)}"
            reason = rng.choice(reasons)
            error = rng.choice(errors)
            now += rng.uniform(0.1, 30.0)
            sleeps: list[float] = []

            res = quota_retry.handle_stop_event(
                self._payload(reason, error, conv_id=conv),
                sleep_fn=sleeps.append,
                now_fn=lambda t=now: t,
                rng=rng,
            )

            # Invariant 1: strict protojson schema
            self.assertIn("decision", res)
            self.assertIn(res["decision"], ("continue", "stop"))
            self.assertTrue(set(res.keys()).issubset(ALLOWED_STOP_OUTPUT_KEYS))

            # Invariant 2: never continue on non-retryable reasons or non-quota errors
            if reason != "ERROR" or not quota_retry.is_usage_limit_error(error):
                self.assertEqual(res["decision"], "stop")
                self.assertEqual(sleeps, [])

            # Invariant 3: consecutive continues per conversation never exceed max_attempts (4)
            if reason in ("NO_TOOL_CALL", "USER_CANCELED"):
                streaks[conv] = 0
            elif res["decision"] == "continue":
                streaks[conv] = streaks.get(conv, 0) + 1
                self.assertLessEqual(streaks[conv], 4)
                self.assertEqual(len(sleeps), 1)
                self.assertGreaterEqual(sleeps[0], 1.0)
                self.assertLessEqual(sleeps[0], 200.0)

    def test_end_to_end_hooks_json_command(self) -> None:
        """Execute the exact command declared in .agents/hooks.json via stdin/stdout."""
        agents_dir = HOOKS_DIR.parent
        hooks_cfg = json.loads((agents_dir / "hooks.json").read_text(encoding="utf-8"))
        cmd = hooks_cfg["quota-auto-retry"]["Stop"][0]["command"]

        env = os.environ.copy()
        env["XQCODE_RETRY_BASE_SECS"] = "1"
        env["XQCODE_RETRY_JITTER_RATIO"] = "0"
        env["XQCODE_RETRY_MAX_WAIT_SECS"] = "10"

        # 1. Trigger a real retry with 1s wait (using Retry-After: 0 -> clamped to 2s or base 1s)
        proc = subprocess.run(
            cmd,
            shell=True,
            cwd=agents_dir,
            input=json.dumps(self._payload("ERROR", "HTTP 429 Too Many Requests")),
            text=True,
            capture_output=True,
            env=env,
            timeout=10,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        out = json.loads(proc.stdout)
        self.assertEqual(out["decision"], "continue")
        self.assertTrue(set(out.keys()).issubset(ALLOWED_STOP_OUTPUT_KEYS))

        # 2. Verify clean stop on NO_TOOL_CALL
        proc2 = subprocess.run(
            cmd,
            shell=True,
            cwd=agents_dir,
            input=json.dumps(self._payload("NO_TOOL_CALL", "")),
            text=True,
            capture_output=True,
            env=env,
            timeout=10,
        )
        self.assertEqual(proc2.returncode, 0, proc2.stderr)
        self.assertEqual(json.loads(proc2.stdout), {"decision": "stop"})


if __name__ == "__main__":
    unittest.main()
