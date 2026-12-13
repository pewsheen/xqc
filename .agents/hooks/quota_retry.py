#!/usr/bin/env python3
"""Antigravity Stop hook: automatic retry on provider usage / rate / quota limits.

Reads the Antigravity Stop hook JSON payload from stdin and writes a strict
protojson StopHookResult (`{"decision": "continue" | "stop", ...}`) to stdout.

Behavior:
- Ignores normal completions (`NO_TOOL_CALL`), user cancellations (`USER_CANCELED`),
  custom hook terminations, and non-quota errors (auth failures, code errors, etc.).
- Resets per-conversation retry counters after clean completions or user cancels.
- Detects provider usage limits, HTTP 429 / 529, gRPC RESOURCE_EXHAUSTED, and
  temporary capacity exhaustion errors.
- Parses explicit reset durations or ISO-8601 timestamps when present; otherwise
  applies bounded exponential backoff with deterministic-capable jitter.
- Persists retry state under `<artifactDirectoryPath>/scratch/.quota_retry_state.json`
  (or fallback temp dir) with file locking so concurrent runs never corrupt state.
- Refuses to hang past `XQCODE_RETRY_MAX_WAIT_SECS` (default: 300s) or exceed
  `XQCODE_RETRY_MAX_ATTEMPTS` (default: 5).

Environment overrides:
- XQCODE_RETRY_MAX_ATTEMPTS: max consecutive retries per failure streak (default 5)
- XQCODE_RETRY_BASE_SECS: initial backoff in seconds (default 15)
- XQCODE_RETRY_MAX_BACKOFF_SECS: exponential backoff cap in seconds (default 180)
- XQCODE_RETRY_MAX_WAIT_SECS: max total wait before giving up (default 300)
- XQCODE_RETRY_JITTER_RATIO: jitter fraction 0.0..0.5 (default 0.15)
- XQCODE_RETRY_STATE_FILE: override state file path (useful for testing)
"""

from __future__ import annotations

import datetime as dt
import json
import os
import pathlib
import random
import re
import secrets
import sys
import time
from typing import Any, Callable

MAX_STDIN_BYTES = 1_048_576
MAX_STATE_BYTES = 1_048_576
_NOFOLLOW_FLAG = getattr(os, "O_NOFOLLOW", 0)

# Termination reasons that must NEVER trigger auto-retry.
NON_RETRYABLE_REASONS = frozenset(
    {
        "NO_TOOL_CALL",
        "USER_CANCELED",
        "TERMINAL_STEP_TYPE",
        "TERMINAL_CUSTOM_HOOK",
        "INJECTED_RESPONSE",
        "MAX_INVOCATIONS",
        "MAX_FORCED_INVOCATIONS",
        "MAX_TOKEN_BUDGET_EXCEEDED",
    }
)

# Permanent auth/config errors that must NOT be retried even if phrasing overlaps.
PERMANENT_ERROR_PATTERNS = (
    re.compile(r"\b401\b|\bunauthorized\b|\binvalid[_\s-]?api[_\s-]?key\b", re.I),
    re.compile(r"\b403\b|\bforbidden\b|\bpermission[_\s-]?denied\b", re.I),
    re.compile(r"\baccount\s+(suspended|banned|disabled)\b", re.I),
    re.compile(r"\bbilling\s+(not\s+enabled|disabled|inactive)\b", re.I),
    re.compile(r"\btoken\s+(expired|revoked)\b|\bnot\s+logged\s+in\b", re.I),
)

# Transient usage-limit / rate-limit / quota / capacity patterns across providers
# (Antigravity/Gemini, Claude, OpenAI/Codex, OpenCode, Pi).
USAGE_LIMIT_PATTERNS = (
    re.compile(r"\b429\b|\b529\b", re.I),
    re.compile(r"\bresource[_\s-]?exhausted\b", re.I),
    re.compile(r"\btoo\s+many\s+requests\b", re.I),
    re.compile(r"\b(usage|rate|quota|spend|request|token)s?[_\s-]?limit(ed|s)?\b", re.I),
    re.compile(r"\bratelimit(ed)?\b", re.I),
    re.compile(r"\bquota\s+(exceeded|exhausted|reached|depleted)\b", re.I),
    re.compile(r"\bexceeded\s+(your\s+)?(current\s+)?(quota|usage|rate)\b", re.I),
    re.compile(r"\b(hit|reached)\s+(your\s+)?(usage|rate|plan|weekly|hourly|5-hour)\s+limit\b", re.I),
    re.compile(r"\bout\s+of\s+(quota|capacity|credits)\b", re.I),
    re.compile(r"\b(overloaded[_\s-]?error|temporarily\s+overloaded|capacity\s+exhausted|model\s+is\s+overloaded)\b", re.I),
    re.compile(r"\b(requests|tokens)\s+per\s+(minute|hour|day)\b", re.I),
)

# Explicit wait-duration extractors (checked in priority order).
RETRY_AFTER_HEADER_RE = re.compile(
    r"(?:retry[_\s-]?after)\s*[:=]\s*(\d+(?:\.\d+)?)\s*"
    r"(milliseconds?|msec|ms|seconds?|secs?|sec|s|minutes?|mins?|min|m|hours?|hrs?|hr|h)?(?![a-z])",
    re.I,
)
RELATIVE_COMPOUND_RE = re.compile(
    r"(?:try\s+again|retry|resets?|available|wait)\s+(?:in|after)\s+"
    r"(?:(\d+)\s*(?:hours?|hrs?|hr|h)(?![a-z])\s*)?"
    r"(?:(\d+)\s*(?:minutes?|mins?|min|m)(?![a-z])\s*)?"
    r"(?:(\d+(?:\.\d+)?)\s*(?:seconds?|secs?|sec|s)(?![a-z])\s*)?"
    r"(?:(\d+(?:\.\d+)?)\s*(?:milliseconds?|msec|ms)(?![a-z]))?",
    re.I,
)
ISO_TIMESTAMP_RE = re.compile(
    r"(?:resets?|try\s+again|retry|available)\s+(?:at|after)\s+"
    r"(\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2}))",
    re.I,
)


def _env_int(name: str, default: int, minimum: int = 0) -> int:
    raw = os.environ.get(name)
    if raw is None or not raw.strip():
        return default
    try:
        return max(minimum, int(raw))
    except ValueError:
        return default


def _env_float(name: str, default: float, minimum: float = 0.0, maximum: float = 1.0) -> float:
    raw = os.environ.get(name)
    if raw is None or not raw.strip():
        return default
    try:
        val = float(raw)
        return max(minimum, min(maximum, val))
    except ValueError:
        return default


def is_usage_limit_error(error_text: str) -> bool:
    """Return True iff `error_text` represents a retryable usage/rate/quota limit."""
    if not error_text or not error_text.strip():
        return False
    for perm in PERMANENT_ERROR_PATTERNS:
        if perm.search(error_text):
            return False
    return any(pat.search(error_text) for pat in USAGE_LIMIT_PATTERNS)


def parse_retry_after_seconds(error_text: str, now_ts: float | None = None) -> float | None:
    """Extract an explicit wait duration in seconds from provider error text, if present."""
    if not error_text:
        return None

    m = RETRY_AFTER_HEADER_RE.search(error_text)
    if m:
        val = float(m.group(1))
        unit = (m.group(2) or "s").lower()
        if unit.startswith(("ms", "millisecond")):
            return max(0.0, val / 1000.0)
        if unit.startswith("m"):
            return max(0.0, val * 60.0)
        if unit.startswith("h"):
            return max(0.0, val * 3600.0)
        return max(0.0, val)

    m = RELATIVE_COMPOUND_RE.search(error_text)
    if m and any(m.groups()):
        hours = int(m.group(1) or 0)
        mins = int(m.group(2) or 0)
        secs = float(m.group(3) or 0.0)
        millis = float(m.group(4) or 0.0)
        total = hours * 3600.0 + mins * 60.0 + secs + (millis / 1000.0)
        if total > 0:
            return total

    m = ISO_TIMESTAMP_RE.search(error_text)
    if m:
        ts_raw = m.group(1).replace(" ", "T")
        if ts_raw.endswith("Z"):
            ts_raw = ts_raw[:-1] + "+00:00"
        # Normalize +HHMM to +HH:MM for Python's fromisoformat safety
        if re.search(r"[+-]\d{4}$", ts_raw):
            ts_raw = ts_raw[:-2] + ":" + ts_raw[-2:]
        try:
            target = dt.datetime.fromisoformat(ts_raw)
            now = (
                dt.datetime.fromtimestamp(now_ts, tz=dt.timezone.utc)
                if now_ts is not None
                else dt.datetime.now(dt.timezone.utc)
            )
            delta = (target.astimezone(dt.timezone.utc) - now).total_seconds()
            return max(1.0, delta)
        except ValueError:
            pass

    return None


def compute_wait_seconds(
    attempt: int,
    parsed_wait: float | None,
    base_secs: int,
    max_backoff_secs: int,
    jitter_ratio: float,
    rng: random.Random | None = None,
) -> float:
    """Compute sleep duration (seconds) for 1-indexed `attempt`."""
    if parsed_wait is not None:
        base = max(1.0, parsed_wait)
        # Add tiny positive buffer so we land strictly after the provider window opens.
        return base + 1.0

    exp = min(float(max_backoff_secs), float(base_secs) * (2 ** max(0, attempt - 1)))
    if jitter_ratio <= 0.0:
        return exp
    rand = rng.random() if rng is not None else random.random()
    # Jitter in [1 - jitter_ratio, 1 + jitter_ratio]
    factor = 1.0 + (rand * 2.0 - 1.0) * jitter_ratio
    return max(1.0, min(float(max_backoff_secs), exp * factor))


def resolve_state_path(payload: dict[str, Any]) -> pathlib.Path:
    override = os.environ.get("XQCODE_RETRY_STATE_FILE")
    if override:
        return pathlib.Path(override)
    artifact_dir = payload.get("artifactDirectoryPath")
    if isinstance(artifact_dir, str) and artifact_dir.strip():
        return pathlib.Path(artifact_dir) / "scratch" / ".quota_retry_state.json"
    state_dir = pathlib.Path.home() / ".xqcode" / "state"
    try:
        state_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
        os.chmod(state_dir, 0o700)
    except OSError:
        pass
    return state_dir / "quota_retry_state.json"


def _open_private_nofollow(path: pathlib.Path, flags: int, mode: int = 0o600) -> int:
    """Open `path` refusing symlinks (`O_NOFOLLOW`) and enforcing `0o600` mode."""
    fd = os.open(str(path), flags | _NOFOLLOW_FLAG, mode)
    try:
        if flags & (os.O_WRONLY | os.O_RDWR | os.O_CREAT):
            os.fchmod(fd, mode)
    except (AttributeError, OSError):
        pass
    return fd


def _with_state_lock(path: pathlib.Path, fn: Callable[[dict[str, Any]], Any]) -> Any:
    """Execute `fn(state)` under an advisory file lock and atomically persist mutations."""
    lock_file = None
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        lock_path = path.with_suffix(".lock")
        fd = _open_private_nofollow(lock_path, os.O_CREAT | os.O_RDWR, 0o600)
        lock_file = os.fdopen(fd, "r+", encoding="utf-8")
        try:
            import fcntl

            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        except (ImportError, OSError):
            pass
    except OSError as exc:
        print(f"[quota-auto-retry] warning: unable to lock state file: {exc}", file=sys.stderr)
        lock_file = None

    try:
        state = load_state(path)
        before = json.dumps(state, sort_keys=True)
        result = fn(state)
        after = json.dumps(state, sort_keys=True)
        if after != before:
            save_state(path, state)
        return result
    finally:
        if lock_file is not None:
            try:
                import fcntl

                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)
            except (ImportError, OSError):
                pass
            lock_file.close()


def load_state(path: pathlib.Path) -> dict[str, Any]:
    try:
        fd = _open_private_nofollow(path, os.O_RDONLY, 0o600)
        with os.fdopen(fd, "r", encoding="utf-8") as fh:
            raw = fh.read(MAX_STATE_BYTES)
        data = json.loads(raw)
        if isinstance(data, dict):
            return data
    except (OSError, json.JSONDecodeError):
        pass
    return {}


def save_state(path: pathlib.Path, state: dict[str, Any]) -> None:
    tmp_path: pathlib.Path | None = None
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        if path.is_symlink():
            raise OSError(f"refusing to write symlink state path: {path}")
        tmp_path = path.parent / f".quota_retry_{secrets.token_hex(8)}.tmp"
        fd = _open_private_nofollow(
            tmp_path,
            os.O_CREAT | os.O_EXCL | os.O_WRONLY,
            0o600,
        )
        with os.fdopen(fd, "w", encoding="utf-8") as tmp:
            tmp.write(json.dumps(state, indent=2, sort_keys=True))
            tmp.flush()
        if path.is_symlink():
            raise OSError(f"refusing to overwrite symlink state path: {path}")
        tmp_path.replace(path)
    except OSError as exc:
        if tmp_path is not None:
            try:
                tmp_path.unlink(missing_ok=True)
            except OSError:
                pass
        print(f"[quota-auto-retry] warning: failed to persist state: {exc}", file=sys.stderr)


def handle_stop_event(
    payload: dict[str, Any],
    *,
    sleep_fn: Callable[[float], None] = time.sleep,
    now_fn: Callable[[], float] = time.time,
    rng: random.Random | None = None,
) -> dict[str, Any]:
    """Process a Stop hook payload and return a strict protojson StopHookResult."""
    conv_id = str(payload.get("conversationId") or "default")
    reason = str(payload.get("terminationReason") or "")
    error_text = str(payload.get("error") or "")
    state_path = resolve_state_path(payload)

    # Clean completion or explicit user cancel resets consecutive failure streak.
    if reason in ("NO_TOOL_CALL", "USER_CANCELED"):
        _with_state_lock(state_path, lambda state: state.pop(conv_id, None))
        return {"decision": "stop"}

    if reason in NON_RETRYABLE_REASONS:
        return {"decision": "stop"}

    if not is_usage_limit_error(error_text):
        return {"decision": "stop"}

    max_attempts = _env_int("XQCODE_RETRY_MAX_ATTEMPTS", 5, minimum=0)
    base_secs = _env_int("XQCODE_RETRY_BASE_SECS", 15, minimum=1)
    max_backoff_secs = _env_int("XQCODE_RETRY_MAX_BACKOFF_SECS", 180, minimum=1)
    max_wait_secs = _env_int("XQCODE_RETRY_MAX_WAIT_SECS", 300, minimum=1)
    jitter_ratio = _env_float("XQCODE_RETRY_JITTER_RATIO", 0.15, minimum=0.0, maximum=0.5)

    def _plan_retry(state: dict[str, Any]) -> tuple[str, int, float, str | None]:
        entry = state.get(conv_id) if isinstance(state.get(conv_id), dict) else {}
        now_ts = now_fn()
        prev_attempts = int(entry.get("attempts", 0))
        last_ts = float(entry.get("lastRetryTs", 0.0))

        # If the previous retry was over 30 minutes ago, treat this as a fresh streak.
        if last_ts > 0 and (now_ts - last_ts) > 1800:
            prev_attempts = 0

        next_attempt = prev_attempts + 1
        if next_attempt > max_attempts:
            return ("exhausted", prev_attempts, 0.0, None)

        parsed_wait = parse_retry_after_seconds(error_text, now_ts=now_ts)
        wait_secs = compute_wait_seconds(
            attempt=next_attempt,
            parsed_wait=parsed_wait,
            base_secs=base_secs,
            max_backoff_secs=max_backoff_secs,
            jitter_ratio=jitter_ratio,
            rng=rng,
        )

        if wait_secs > max_wait_secs:
            resume_iso = dt.datetime.fromtimestamp(
                now_ts + wait_secs, tz=dt.timezone.utc
            ).isoformat()
            state[conv_id] = {
                "attempts": prev_attempts,
                "lastRetryTs": now_ts,
                "deferredResumeAt": resume_iso,
                "lastError": error_text[:500],
            }
            return ("deferred", prev_attempts, wait_secs, resume_iso)

        state[conv_id] = {
            "attempts": next_attempt,
            "lastRetryTs": now_ts,
            "lastWaitSecs": round(wait_secs, 2),
            "lastError": error_text[:500],
        }
        return ("retry", next_attempt, wait_secs, None)

    action, next_attempt, wait_secs, resume_iso = _with_state_lock(state_path, _plan_retry)

    if action == "exhausted":
        print(
            f"[quota-auto-retry] exhausted {max_attempts} attempts for {conv_id}; stopping.",
            file=sys.stderr,
        )
        return {"decision": "stop"}

    if action == "deferred":
        print(
            f"[quota-auto-retry] provider reset ({wait_secs:.0f}s) exceeds max_wait_secs "
            f"({max_wait_secs}s); resume at {resume_iso}. Stopping hook cleanly.",
            file=sys.stderr,
        )
        return {"decision": "stop"}

    print(
        f"[quota-auto-retry] usage limit detected (attempt {next_attempt}/{max_attempts}); "
        f"sleeping {wait_secs:.1f}s before auto-resuming.",
        file=sys.stderr,
    )
    sleep_fn(wait_secs)

    return {
        "decision": "continue",
        "reason": (
            f"Provider usage/rate limit hit; auto-retried after waiting {wait_secs:.1f}s "
            f"(attempt {next_attempt}/{max_attempts}). Continue seamlessly from where you left off."
        ),
    }


def main() -> int:
    raw = sys.stdin.read(MAX_STDIN_BYTES + 1)
    if len(raw) > MAX_STDIN_BYTES:
        print(
            f"[quota-auto-retry] stdin payload exceeds {MAX_STDIN_BYTES} bytes; stopping.",
            file=sys.stderr,
        )
        sys.stdout.write(json.dumps({"decision": "stop"}) + "\n")
        sys.stdout.flush()
        return 0
    if not raw.strip():
        sys.stdout.write(json.dumps({"decision": "stop"}) + "\n")
        return 0
    try:
        payload = json.loads(raw)
        if not isinstance(payload, dict):
            payload = {}
    except json.JSONDecodeError as exc:
        print(f"[quota-auto-retry] invalid stdin JSON: {exc}", file=sys.stderr)
        sys.stdout.write(json.dumps({"decision": "stop"}) + "\n")
        return 0

    result = handle_stop_event(payload)
    sys.stdout.write(json.dumps(result) + "\n")
    sys.stdout.flush()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
