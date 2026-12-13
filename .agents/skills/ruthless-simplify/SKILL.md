---
name: ruthless-simplify
description: >-
  Stress-profile under worst-case load until hitting target performance budgets (e.g. 120fps,
  low memory, sub-16ms input latency), then ruthlessly delete dead code, redundant abstractions,
  and AI-generated monolith bloat without breaking any invariant. Use when asked to profile,
  optimize, "delete half the codebase", or de-slopify after a heavy mega-cook.
---

# Ruthless Simplification & Stress Profiling

AI swarms are great at shipping fast—and notorious for leaving behind 8,000-line monoliths, speculative abstractions, duplicate helpers, and hidden O(N²) loops. This skill enforces **measure-first optimization** followed by **aggressive code deletion**.

## Phase 1: Lock the Safety Net

Never optimize or delete code blind.
1. Ensure all unit, integration, and property/regression tests pass (see [`empirical-verify`](../empirical-verify/SKILL.md)).
2. Capture baseline metrics (binary size, LOC, build time, RAM, frame time / p99 latency) so improvements are empirically proven.

## Phase 2: Worst-Case Stress Profiling ("200 Exploding Cars Downtown")

1. **Build a Reproducible Stress Harness** simulating peak hostile load:
   - Games: 200 simultaneous explosions, max AI entities, dense downtown geometry, worst-case particle/audio bursts.
   - ADE / Systems (`xQcode`): 50 concurrent streaming PTYs at 10,000 lines/sec, 20-agent swarm events, giant 100k-line diffs, rapid tab switching and reconnect storms.
2. **Measure Before Touching Code**: Capture real profiles (flamegraphs, allocation counts, frame-time histograms p50/p95/p99, lock contention).
3. **Fix Real Hotspots Only**:
   - Eliminate per-frame/per-line allocations, lock contention on render threads, quadratic scans, redundant IPC serialization, and unvirtualized DOM/list rendering.
   - Re-profile after every change until the target budget (e.g., steady 120fps / <8.3ms frame time / <300MB RAM) holds under sustained load.

## Phase 3: Delete Half the Codebase (Without Breaking Anything)

Hunt and delete AI-generated slop systematically:
1. **Dead & Speculative Code**: Remove unused modules, dead feature flags, unreachable branches, orphaned prototypes from Best-of-N runs, and unused dependencies.
2. **Collapse Premature Abstractions**: Inline single-implementation traits/interfaces, pointless pass-through wrappers, and over-engineered factories that hide 10 lines of logic behind 5 files.
3. **Break Up Vibe-Slop Monoliths**: Split sprawling multi-thousand-line god-files into crisp, cohesive modules with clean, narrow data boundaries.
4. **Unify Duplicate Paths**: Merge copy-pasted logic created by parallel swarm workers into one canonical implementation.
5. **Shrink State Surface**: Derive state instead of duplicating it across caches; eliminate synchronization bugs by having a single source of truth.

## Phase 4: Proof of Net Improvement

Run the full test suite AND the Phase 2 stress benchmark again. Report:
- **Lines Deleted / Net LOC Delta** (files removed, complexity reduced)
- **Performance Delta** (before vs. after FPS / p99 latency / RAM / binary size)
- **Regression Proof** (all unit, E2E, and property tests passing with zero failures)
