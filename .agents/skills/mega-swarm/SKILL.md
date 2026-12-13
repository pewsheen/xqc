---
name: mega-swarm
description: >-
  Orchestrate parallel multi-agent swarms for Rage Engineering: parallel feature fan-out,
  Best-of-N Tournament Megacooking, Adversarial Grief/Rat Swarms, cross-model red-teaming,
  git worktree isolation, and adaptive concurrency governance. Use when the user asks to
  "swarm", "swarm it harder", "megacook N versions", "mass swarm", or tackle a large
  multi-track mission concurrently.
---

# Mega Swarm Orchestration

Coordinate a swarm of specialized agents to compress days of serial work into parallel execution—while keeping **one coordinator** strictly accountable for integration, correctness, and machine health.

## Pre-Flight Lock-In (Mandatory Before Spawning)

1. **Read the terrain.** Inspect the repo, build/test commands, and exact failure or goal before spawning a single worker. Never fan out blind.
2. **Define the contract.** Write down the shared interfaces, file boundaries, and acceptance tests so workers cannot collide on the same files or invent incompatible schemas.
3. **Establish a green checkpoint.** Ensure the base branch/worktree builds cleanly (or record the exact failing baseline) so every worker starts from a known state.

## The 5 Swarm Patterns

### 1. Parallel Fan-Out (Macrotasking)
Use for multi-component builds (e.g., daemon + UI + adapters + tests).
- Partition strictly by **disjoint file ownership** (no two workers editing the same file concurrently).
- Every worker brief must specify:
  1. **Exact goal** and how its slice fits the whole system.
  2. **Owned files / directories** (and read-only dependencies).
  3. **Interface contract** (types, RPC schema, CLI flags).
  4. **Required empirical proof** (commands/tests it must pass before returning).
- While workers cook, the coordinator builds the critical-path spine or integration harness—never sit idle if foundational glue is unblocked.

### 2. Tournament Megacook (Best-of-N Parallel Prototypes)
Use when the prompt says *"megacook 5 different versions in parallel, keep the best and delete the others"* or when UX/architecture feel is uncertain.
- Spawn `N` workers in **isolated git worktrees** (or isolated branches/directories), each assigned a genuinely distinct architectural or design thesis (not 5 copies of the same boilerplate).
- Define an objective **Scoring Rubric** upfront:
  - Empirical pass rate (builds, tests, zero crashes)
  - Latency / FPS / resource footprint
  - Craft / UX quality (verified visually or via live interaction)
  - Code simplicity (lines of code, dependency weight)
- Evaluate all `N` empirically, present a crisp comparison table, merge **only the winner**, and **delete the losing worktrees/branches completely** so dead prototypes never pollute the repo.

### 3. Adversarial Grief / Rat Swarm
Use when the prompt says *"mass swarm headless bots to grief the map / play like disgusting rats / find every degenerate strategy"*.
- Build a **fast, headless, deterministic simulation / fuzz harness** first (do not waste LLM tokens per simulated bot; use agents to write and run massively parallel headless bots/fuzzers in Rust/Python/Go!).
- Spawn specialized adversarial subagents targeting distinct exploit classes:
  - **Physics / Boundary Griefers**: clipping, OOB, NaN transforms, teleport glitches.
  - **Economy / State Dupers**: concurrency races, cancel-frame dupes, integer overflow/underflow, save-scum loops.
  - **Degenerate Meta Rats**: optimal boring/unintended strategies (camping, infinite stalls, safe farming loops).
  - **Chaos / Crash Stressors**: malformed inputs, disconnect/reconnect storms, 200-entity burst spawns.
- **Replay Seed Rule**: Every crash, softlock, dupe, or degenerate exploit MUST be saved as a deterministic **replay seed** + minimal repro test. Patch the root cause, re-run the entire corpus, and do not stop until 100% pass.

### 4. Cross-Model Swarm (Fire, Recruit, & Red-Team)
Leverage distinct provider strengths instead of monoculture blind spots:
- **Builder + Auditor**: Have one provider implement (`agy` / `claude` / `codex`), and a different provider run adversarial code review and invariant hunting.
- **Hot-Swap on Stall**: If a worker loops, hedges, or fails twice on the same error, kill/demote it and hand a structured **Lossless Handoff Packet** (see `rage-engineering`) to a fresh worker or different model.

### 5. Adaptive Resource Governor ("Don't Melt the Machine")
Learned directly from xQc crashing his workstation with 53 unmanaged agents:
- **Wave Scheduling**: Scale in bounded waves based on available CPU cores, RAM headroom, and API rate limits.
- **Stall & Duplicate Detection**: Monitor worker state (`working`, `blocked`, `idle`, `error`). Kill redundant workers immediately and merge duplicate hypotheses.
- **Backpressure (`swarm a little bit less`)**: If host memory >85%, build locks contend, or token burn spikes without test progress, drop concurrency, serialize the hot build step, and continue smoothly.
- **Quota & Usage-Limit Auto-Retry**: Never drop a mission on transient `429` / `529` / `RESOURCE_EXHAUSTED` / rolling-window limits. Parse reset timestamps or apply bounded exponential backoff with jitter (strictly never retrying `401`/`403` auth errors or user cancels); on extended windows, either schedule a deferred resume or fail over to another authorized provider using a Lossless Handoff Packet.
- **Remote Offload**: When a remote session daemon (`xqcd` / SSH / Tailscale worker) is available, dispatch heavy fuzzing, profiling, and Best-of-N builds remotely.

## Walkback Protocol ("I Overcooked")

If the user cancels or walks back part of a running mission:
1. Immediately stop/kill only the workers attached to the canceled scope.
2. Drop their unmerged worktrees/branches cleanly.
3. Preserve all unaffected parallel tracks and the original core objective.
4. Report in 2 lines what was canceled and what is still cooking.

## Integration & Sign-Off

The swarm is **never done** when workers merely reply "done":
1. Inspect every worker's diff for contract drift, leftover debug slop, or unintended deletions.
2. Integrate onto the main working branch, resolving conflicts deliberately.
3. Run the full build + test + empirical verification suite via [`empirical-verify`](../empirical-verify/SKILL.md).
4. Tear down temporary worktrees and finished worker processes so zero zombies remain.
