#!/usr/bin/env python3
"""Optional xQcode Python sidecar.

Provides:
1. Antigravity Python SDK (`google-antigravity`) bridge over NDJSON stdio when installed.
2. Python overlay plugin runner speaking xQcode's `OverlayContext -> OverlayVerdict` JSON protocol.

Runs strictly on the daemon host (never bundled into mobile clients).
"""

from __future__ import annotations

import argparse
import asyncio
import importlib
import importlib.util
import json
import os
import pathlib
import stat
import sys
from typing import Any


def resolve_allowed_roots(cli_dirs: list[str] | None = None) -> list[pathlib.Path]:
    """Build the deduplicated list of resolved allowed plugin root directories."""
    raw_entries: list[str] = []
    if cli_dirs:
        raw_entries.extend(cli_dirs)
    env_roots = os.environ.get("XQCODE_PLUGIN_ROOTS", "")
    if env_roots:
        raw_entries.extend(part for part in env_roots.split(os.pathsep) if part.strip())

    roots: list[pathlib.Path] = []
    seen: set[pathlib.Path] = set()
    for entry in raw_entries:
        stripped = entry.strip()
        if not stripped:
            continue
        resolved = pathlib.Path(stripped).resolve()
        if resolved not in seen:
            seen.add(resolved)
            roots.append(resolved)
    return roots


def check_antigravity_sdk() -> dict[str, Any]:
    try:
        spec = importlib.util.find_spec("google.antigravity")
    except ModuleNotFoundError:
        spec = None
    return {
        "installed": spec is not None,
        "module": "google.antigravity",
        "python": sys.version.split()[0],
    }


def load_python_overlay(
    script_path: str,
    allowed_roots: list[pathlib.Path] | None = None,
) -> Any:
    if not isinstance(script_path, str) or not script_path.strip() or "\x00" in script_path:
        raise ValueError("Overlay script path must be a non-empty valid path")

    raw_path = pathlib.Path(script_path)
    if raw_path.suffix != ".py":
        raise ValueError(f"Overlay script must have a .py extension: {script_path}")

    try:
        resolved = raw_path.resolve(strict=True)
    except OSError as exc:
        raise RuntimeError(f"Overlay script does not exist or cannot be resolved: {script_path}") from exc

    if resolved.suffix != ".py":
        raise ValueError(f"Resolved overlay script must have a .py extension: {resolved}")

    try:
        st = resolved.stat()
    except OSError as exc:
        raise RuntimeError(f"Unable to stat overlay script {resolved}") from exc
    if not stat.S_ISREG(st.st_mode):
        raise ValueError(f"Overlay script must be a regular file: {resolved}")

    effective_roots = (
        resolve_allowed_roots()
        if allowed_roots is None
        else [pathlib.Path(r).resolve() for r in allowed_roots]
    )
    if effective_roots:
        if not any(resolved.is_relative_to(root) for root in effective_roots):
            raise PermissionError(
                f"Overlay script {resolved} is outside allowed plugin roots"
            )
    elif raw_path.is_symlink():
        parent_root = raw_path.parent.resolve()
        if not resolved.is_relative_to(parent_root):
            raise PermissionError(
                f"Overlay symlink {raw_path} escapes its parent directory ({parent_root})"
            )

    spec = importlib.util.spec_from_file_location(f"xqcode_overlay_{resolved.stem}", resolved)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"Unable to load overlay module at {resolved}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    if not hasattr(mod, "on_overlay"):
        raise RuntimeError(f"Overlay module {resolved} must define `on_overlay(ctx: dict) -> dict`")
    return mod.on_overlay


async def run_agy_sdk_prompt(prompt: str, system_instructions: str | None = None) -> dict[str, Any]:
    if not check_antigravity_sdk()["installed"]:
        return {
            "status": "error",
            "message": "google-antigravity Python SDK is not installed (`pip install google-antigravity`).",
        }
    ag = importlib.import_module("google.antigravity")
    cfg = ag.LocalAgentConfig(
        system_instructions=system_instructions or "You are an xQcode Rage Engineering agent.",
        capabilities=ag.CapabilitiesConfig(),
    )
    chunks: list[str] = []
    thoughts: list[str] = []
    tool_calls: list[dict[str, Any]] = []
    async with ag.Agent(cfg) as agent:
        response = await agent.chat(prompt)
        async for token in response:
            chunks.append(str(token))
        if hasattr(response, "thoughts"):
            async for t in response.thoughts:
                thoughts.append(str(t))
        if hasattr(response, "tool_calls"):
            async for tc in response.tool_calls:
                tool_calls.append({"name": getattr(tc, "name", ""), "args": getattr(tc, "args", {})})
    return {
        "status": "ok",
        "text": "".join(chunks),
        "thoughts": thoughts,
        "tool_calls": tool_calls,
    }


async def handle_command(
    req: dict[str, Any],
    allowed_roots: list[pathlib.Path] | None = None,
) -> dict[str, Any]:
    if not isinstance(req, dict):
        return {"status": "error", "message": "Sidecar request must be a JSON object"}
    cmd = req.get("cmd")
    if cmd == "ping":
        return {"status": "ok", "sidecar": "xqcode-py", "sdk": check_antigravity_sdk()}
    if cmd == "overlay":
        fn = load_python_overlay(str(req.get("script", "")), allowed_roots=allowed_roots)
        verdict = fn(req.get("context", {}))
        if not isinstance(verdict, dict) or "verdict" not in verdict:
            return {"status": "ok", "result": {"verdict": "continue"}}
        return {"status": "ok", "result": verdict}
    if cmd == "agy_chat":
        return await run_agy_sdk_prompt(
            prompt=str(req.get("prompt", "")),
            system_instructions=req.get("system_instructions"),
        )
    return {"status": "error", "message": f"Unknown sidecar command: {cmd!r}"}


async def stdio_loop(allowed_roots: list[pathlib.Path] | None = None) -> int:
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            resp = await handle_command(req, allowed_roots=allowed_roots)
        except Exception as exc:  # noqa: BLE001
            resp = {"status": "error", "message": str(exc)}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    return 0


def _run_security_self_tests() -> int:
    """Run built-in negative security regression tests for overlay path containment."""
    import tempfile

    with tempfile.TemporaryDirectory() as tmp:
        base = pathlib.Path(tmp)
        allowed = base / "plugins"
        outside = base / "outside"
        allowed.mkdir()
        outside.mkdir()

        good_py = allowed / "good.py"
        good_py.write_text("def on_overlay(ctx):\n    return {'verdict': 'continue'}\n", encoding="utf-8")

        non_py = allowed / "evil.sh"
        non_py.write_text("#!/bin/sh\necho hi\n", encoding="utf-8")

        dir_py = allowed / "folder.py"
        dir_py.mkdir()

        outside_py = outside / "escape.py"
        outside_py.write_text("def on_overlay(ctx):\n    return {'verdict': 'continue'}\n", encoding="utf-8")

        symlink_escape = allowed / "link_escape.py"
        symlink_escape.symlink_to(outside_py)

        # 1. Valid .py file inside allowed root succeeds.
        fn = load_python_overlay(str(good_py), allowed_roots=[allowed])
        assert fn({}) == {"verdict": "continue"}

        # 2. Non-.py file is rejected (with or without allowed_roots).
        for roots in ([allowed], []):
            try:
                load_python_overlay(str(non_py), allowed_roots=roots)
                raise AssertionError("Expected non-.py script to be rejected")
            except ValueError:
                pass

        # 3. Directory named *.py is rejected as non-regular file.
        try:
            load_python_overlay(str(dir_py), allowed_roots=[allowed])
            raise AssertionError("Expected directory named .py to be rejected")
        except ValueError:
            pass

        # 4. Out-of-root .py file is rejected when allowed_roots is configured.
        try:
            load_python_overlay(str(outside_py), allowed_roots=[allowed])
            raise AssertionError("Expected out-of-root script to be rejected")
        except PermissionError:
            pass

        # 5. Traversal path escaping allowed root is rejected.
        try:
            load_python_overlay(str(allowed / ".." / "outside" / "escape.py"), allowed_roots=[allowed])
            raise AssertionError("Expected traversal script to be rejected")
        except PermissionError:
            pass

        # 6. Symlink inside allowed root pointing outside is rejected (both with and without roots).
        for roots in ([allowed], []):
            try:
                load_python_overlay(str(symlink_escape), allowed_roots=roots)
                raise AssertionError("Expected escaping symlink to be rejected")
            except PermissionError:
                pass

        # 7. XQCODE_PLUGIN_ROOTS env var enforces containment automatically.
        prev_env = os.environ.get("XQCODE_PLUGIN_ROOTS")
        try:
            os.environ["XQCODE_PLUGIN_ROOTS"] = str(allowed)
            assert load_python_overlay(str(good_py))({}) == {"verdict": "continue"}
            try:
                load_python_overlay(str(outside_py))
                raise AssertionError("Expected XQCODE_PLUGIN_ROOTS to reject out-of-root script")
            except PermissionError:
                pass
        finally:
            if prev_env is None:
                os.environ.pop("XQCODE_PLUGIN_ROOTS", None)
            else:
                os.environ["XQCODE_PLUGIN_ROOTS"] = prev_env

    print("xqcode_sidecar security self-tests passed (7/7)")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="xQcode Python sidecar")
    parser.add_argument(
        "--plugins-dir",
        action="append",
        default=[],
        help="Allowed plugin root directory (may be specified multiple times).",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run built-in overlay path containment security tests and exit.",
    )
    args = parser.parse_args(argv)
    if args.self_test:
        return _run_security_self_tests()
    allowed_roots = resolve_allowed_roots(args.plugins_dir)
    return asyncio.run(stdio_loop(allowed_roots=allowed_roots))


if __name__ == "__main__":
    raise SystemExit(main())
