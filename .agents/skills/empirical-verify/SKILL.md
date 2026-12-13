---
name: empirical-verify
description: >-
  Empirical verification, invariant proving, counterexample hunting, and permanent
  property-test ratcheting. Use whenever the user says "effort max", "make no mistakes",
  "stop telling me it works", "boot it", "prove invariants", or "turn every bug into a
  permanent property test", and before declaring any non-trivial implementation complete.
---

# Empirical Verification & Invariant Proving

**"Stop telling me it works. Boot it, verify it empirically, or show me the exact failure."**

Code reading is a hypothesis, never proof. Every claim of completion must be backed by executed evidence.

## The Empirical Proof Ladder

Climb as high up this ladder as the task allows—never stop at Level 1 when Level 3+ is runnable:

1. **Level 1 — Static Integrity**: Compiler, typechecker, linter, schema validation pass with zero new errors.
2. **Level 2 — Targeted Tests**: Unit and integration tests cover the changed behavior and edge cases.
3. **Level 3 — Live Runtime Boot**: Actually boot the app, daemon, CLI, or game server. Drive real inputs (RPC calls, PTY streams, UI clicks, HTTP requests) and inspect real outputs, exit codes, and logs.
4. **Level 4 — Invariant & Property Proof**: Run property-based fuzzing (`proptest`, `hypothesis`, `fast-check`) or bounded model checking across thousands of randomized sequences to prove core invariants hold.
5. **Level 5 — Load & Craft Telemetry**: Profile under worst-case stress (e.g., 120fps frame budget with 200 exploding entities, 50 concurrent streaming agent PTYs, sudden network drops and reconnects).

## Invariant Hunting Protocol (`effort max`)

When asked to find and prove implicit invariants (e.g., loot/extraction loops, state machines, session persistence, billing/token accounting):

1. **Enumerate Every Implicit Invariant** explicitly before testing:
   - **Conservation / No Dupes**: Total items/tokens/credits created minus consumed equals holdings + drops (never created from thin air via race conditions or cancel frames).
   - **Liveness / No Softlocks**: From every reachable non-terminal state, a valid path to completion or clean abort exists (no stuck modals, deadlocked locks, or unreachable exits).
   - **Safety / Bounds**: Coordinates stay in-bounds, values never become `NaN`/`Inf`/negative where unsigned, permissions and sandboxes cannot be bypassed.
   - **Crash & Reconnect Resilience**: Killing the UI client or dropping network preserves daemon state and resumes without corrupting transcripts, PTYs, or files.
2. **Attack Every Invariant**:
   - Write a state-machine property test or headless simulation driver generating random/adversarial action interleavings (including concurrent actions, cancels, disconnects, and boundary values).
   - Either report **Proven (under stated model & N=X explored states/runs)** OR return a **minimal shrunk counterexample + deterministic replay seed**.
3. **Zero Silent Failures**: Assert that error paths surface explicit, actionable diagnostics rather than swallowing exceptions or returning fake defaults.

## The Bug-to-Property-Test Ratchet

Every scuffed bug found during playtesting, fuzzing, or user review MUST become a **permanent regression lock**:

1. **Capture the Seed**: Save the exact failing input, event sequence, or RNG seed under the test suite (e.g., `tests/regressions/seeds/`).
2. **Reproduce Red First**: Run the new test and verify it FAILS for the exact reported reason before touching production code.
3. **Fix Root Cause**: Patch the invariant violation—not a brittle special-case band-aid around the symptom.
4. **Generalize to a Property**: Wherever possible, turn the point repro into a generalized property test (e.g., *"for any sequence of grab/drop/disconnect events, total item count is invariant"*) so future swarms can never reintroduce any variant of the bug.
5. **Verify Green**: Re-run both the regression seed and the full test suite, showing exact pass counts and timing.

## Verification Output Contract

Always end a verification run with a compact **Proof Block**:
- **Executed Commands**: Exact commands run
- **Observed Result**: Pass/fail counts, exit codes, key metrics (FPS, p99 latency, memory, seed count)
- **Artifacts**: Paths to screenshots, flamegraphs, or saved replay seeds
- **Unverified Gaps**: Explicitly list anything that could not be booted/verified in the current environment (e.g., macOS-only GPU UI on a Linux VM)
