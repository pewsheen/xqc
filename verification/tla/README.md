# xQcode Formal State-Machine Specification (`docs/spec/`)

This directory contains the formal TLA+ specification and model-checker configuration for xQcode's core state machines, paired with an executable Rust exhaustive BFS verifier and SQLite `Ledger` differential trace test suite in `crates/xqcode-core/src/model_check.rs`.

## Files

- [`XqcodeStateMachine.tla`](./XqcodeStateMachine.tla) — Complete TLA+ specification covering:
  - **Part 1 — Daemon Session Lifecycle, Swarm Hierarchy, One-for-All Isolation & Shutdown:** session creation (`Standard`, `Orchestrator`), orchestrated worker spawning (`Worker` with `dieWithParent`), working/idle transitions, transitive `dieWithParent` kill cascades, daemon restart recovery (resetting stale `Working` states without resurrecting closed sessions), global & per-session One-for-All knowledge isolation, shared memory writes, and clean shutdown.
  - **Part 2 — Center Panel Split-Pane Tree & Settings Overlay:** splitting panes, closing panes with focus reassignment, focusing panes, binding/clearing live sessions on panes, and opening/closing the Settings overlay while preserving the exact pane layout and focus snapshot.
- [`XqcodeStateMachine.cfg`](./XqcodeStateMachine.cfg) — TLC model-checking configuration (`Sessions = {s1, s2, s3}`, `Panes = {p1, p2, p3}`, symmetry reduction, and all state invariants).

## Modeled Invariants

| Scope | Invariant / Property | Meaning |
| --- | --- | --- |
| Global | `TypeOK` | All state variables stay strictly within their modeled domains (`panes /= {}`, `savedPanes /= {}`, valid roles, knowledge modes, and session/pane bindings). |
| Part 1 | `ClosedNeverResurrects` | `activeSessions \cap closedSessions = {}` — closed or killed sessions never reappear after subsequent operations or `DaemonRestart`. |
| Part 1 | `NoOrphanDieWithParent` | Every active session with `dieWithParent = TRUE` has an active parent (`sessionParent[s] \in activeSessions`); transitive cascades eliminate entire `dieWithParent` subtrees atomically. |
| Part 1 | `OneForAllStrictIsolation` | Effective shared-knowledge visibility holds **iff** `oneForAllEnabled /\ knowledgeMode[s] = "OneForAll"`. Shared memory never leaks to `"Own"` sessions or when the global One-for-All switch is disabled. |
| Part 1 | `CleanShutdown` | `~daemonRunning => activeSessions = {}` — shutting down clears all active sessions and detaches pane bindings. |
| Part 2 | `FocusedPaneValid` | `focusedPane \in panes` — focus always points to an open pane. |
| Part 2 | `NoDanglingPaneSession` | Any pane bound to a session (`paneSession[p] /= None`) is currently open (`p \in panes`) and bound to a currently active session (`paneSession[p] \in activeSessions`). |
| Part 2 | `SettingsPreservesLayout` | While Settings is open, `savedPanes = panes`, `savedFocused = focusedPane`, and `savedFocused \in savedPanes`. |
| Part 2 (Action) | `SettingsCloseRestoresLayout` | Closing Settings restores the exact saved pane set and focused pane (`panes' = savedPanes /\ focusedPane' = savedFocused`). Checkable in TLC when `SYMMETRY` is omitted. |

## Running the Rust Exhaustive BFS Verifier & SQLite Differential Tests

The Rust verifier in `crates/xqcode-core/src/model_check.rs` mirrors `XqcodeStateMachine.tla` and runs as part of `cargo test`:

```bash
cargo test --locked -p xqcode-core --lib model_check -- --nocapture
```

What this checks:

1. **`exhaustive_bfs_part1_daemon_and_swarm_invariants`** — Exhaustively explores all **87,116** distinct reachable states and **1,054,668** transitions for Part 1 (3 sessions), verifying `TypeOK`, `ClosedNeverResurrects`, `NoOrphanDieWithParent`, `OneForAllStrictIsolation`, and `CleanShutdown` on every state (including 9,216 3-session cascades, 73,648 working-state reset restarts, 69,870 isolation states, and 52 shutdown-to-restart cycles).
2. **`exhaustive_bfs_part2_split_pane_tree_invariants`** — Exhaustively explores all **5,304** distinct reachable states and **56,148** transitions for Part 2 (3 panes), verifying `FocusedPaneValid`, `NoDanglingPaneSession`, `SettingsPreservesLayout`, and 408 `SettingsCloseRestoresLayout` restore transitions.
3. **`ledger_differential_trace_scenario_lifecycle_cascade_and_isolation`** — Replays a deterministic multi-level cascade, One-for-All toggle, restart, and shutdown scenario directly against a disk-backed SQLite `Ledger`.
4. **`ledger_randomized_multi_step_differential_trace`** — Replays 24 deterministic seeds × 35 randomized steps (840 steps total) with real SQLite disk reopens, asserting exact shadow-model equivalence and zero invariant violations after every step.

## Running TLC (TLA+ Model Checker)

With `tla2tools.jar` installed (Java 11+):

```bash
java -XX:+UseParallelGC -cp /path/to/tla2tools.jar tlc2.TLC \
  -workers auto \
  -config docs/spec/XqcodeStateMachine.cfg \
  docs/spec/XqcodeStateMachine.tla
```

To also check the temporal action property `SettingsCloseRestoresLayout`, comment out `SYMMETRY Symmetry` in `XqcodeStateMachine.cfg` and add:

```tla
PROPERTIES
    SettingsCloseRestoresLayout
```
