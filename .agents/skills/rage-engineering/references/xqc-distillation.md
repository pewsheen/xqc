# xQc Vibe Coding Distillation & Rage Engineering Field Notes

Distilled from xQc's December 2026 vibe coding livestreams (*Rot Run* Roblox extraction shooter & PvZ/dungeon iterations on Claude Code Ultra + ChatGPT GPT-6.3 Astra), `malonehedges/XQC-SWARM`, and multi-agent swarm postmortems.

## 1. What Worked (Patterns to Amplify)

### Outcome-Only Direction ("Spellcaster & Book")
- xQc describes **world feel, spatial scale, player emotion, and core loops** via voice/natural language—never class hierarchies or boilerplate.
- High-taste domain critique ("map is too big for the match loop", "needs bridges linking lower-loot suburbs to the main island", "color-code islands for readability") drives rapid convergence when translated directly into systems changes.

### Uncompromising Execution Pressure
- Refuses hedging ("maybe I'll check, I can't promise"). Demands direct ownership, fast iteration, and concrete delivery.
- Immediately fires/demotes underperforming models and recruits another provider—or forces two frontier providers (e.g., Claude + Astra) to collaborate on the same codebase.

### Massive Parallelism ("Orchestra Conductor")
- Assigns separate agents simultaneously to terrain, vehicles, graphics, audio, and core gameplay loops rather than serializing independent tracks.
- Rapidly prototypes multiple ideas in parallel and kills what feels boring ("I overcooked").

### Live Playtest-Driven Feedback Loop
- Boots the actual game immediately after every cook cycle. Catches absurd emergent bugs (random explosions, broken scale, mismatched casino/mosque geometry) that code-only inspection completely misses.

## 2. What Broke (Failure Modes xQcode & Rage Engineering Must Prevent)

| Observed Failure Mode | Root Cause | Rage Engineering Countermeasure |
| :--- | :--- | :--- |
| **53 Claude Agents Crashed a \$10K PC** | Unbounded local process fan-out without CPU/RAM/IO backpressure | Adaptive Swarm Governor: enforce concurrency caps, monitor host pressure, auto-throttle (`swarm a little bit less`), and offload heavy workers to remote `xqcd` daemons. |
| **\$2K–\$10K+ API Burn & Wasted Throwaway Work** | Fast-mode swarms overwriting work without checkpoints or cost visibility | Live per-agent/per-swarm token burn & quota gauges, budget circuit breakers, git worktree isolation, and atomic rollback checkpoints for instant `"I overcooked"` recovery. |
| **Troubleshooting Nightmares & Regressions** | Agents fixing symptom A while silently breaking system B, or claiming "tested" without running real assertions | [`empirical-verify`](../../empirical-verify/SKILL.md): boot-and-prove discipline, adversarial rat/griefing swarms, replay seeds, and permanent property-test ratchets. |
| **8,000-Line Vibe-Slop Monoliths** | Coding agents happily append to one giant file forever unless forced to refactor | [`ruthless-simplify`](../../ruthless-simplify/SKILL.md): scheduled architecture/profiling passes that cut dead weight and enforce modular boundaries. |
| **Voice Dictation Mishears ("Astrid" vs "Astra'd")** | Generic STT mangles model names, jargon, and rapid-fire speech | Domain-aware voice post-processor with custom hotword dictionary (`Astra'd`, `agy`, `worktree`, `OSC 7501`) and intent confirmation only on destructive actions. |
| **Git Friction ("do the git thing")** | Non-git-obsessed operators shouldn't fight branches, stashes, or merge conflicts manually | Automatic background git worktrees, semantic checkpoints, and coordinator-owned merge queues. |
| **Hallucinated Verification ("Devs Took a Break")** | Agents summarizing planned tests instead of reporting real runtime telemetry | Hard requirement for raw command output, exit codes, frame-time metrics, or captured screenshots before any task transitions to `done`. |
