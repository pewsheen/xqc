#!/usr/bin/env python3
"""Optional xQcode Python sidecar.

Provides:
1. Antigravity Python SDK (`google-antigravity`) bridge over NDJSON stdio when installed.
2. Python overlay plugin runner speaking xQcode's `OverlayContext -> OverlayVerdict` JSON protocol.

Runs strictly on the daemon host (never bundled into mobile clients).
"""

from __future__ import annotations

import asyncio
import importlib
import importlib.util
import json
import pathlib
import sys
from typing import Any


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


def load_python_overlay(script_path: str) -> Any:
    path = pathlib.Path(script_path).resolve()
    spec = importlib.util.spec_from_file_location(f"xqcode_overlay_{path.stem}", path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"Unable to load overlay module at {path}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    if not hasattr(mod, "on_overlay"):
        raise RuntimeError(f"Overlay module {path} must define `on_overlay(ctx: dict) -> dict`")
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


async def handle_command(req: dict[str, Any]) -> dict[str, Any]:
    cmd = req.get("cmd")
    if cmd == "ping":
        return {"status": "ok", "sidecar": "xqcode-py", "sdk": check_antigravity_sdk()}
    if cmd == "overlay":
        fn = load_python_overlay(str(req["script"]))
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


async def stdio_loop() -> int:
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            resp = await handle_command(req)
        except Exception as exc:  # noqa: BLE001
            resp = {"status": "error", "message": str(exc)}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    return 0


if __name__ == "__main__":
    raise SystemExit(asyncio.run(stdio_loop()))
