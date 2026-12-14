# xQcode

> **The Rage Engineering Agent Development Environment (ADE)**
>
> *You are the Spellcaster. xQcode is the Book. Mega swarm, mega cook, verify empirically — zero excuses.*

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](./LICENSE)
[![Status: Early Design](https://img.shields.io/badge/Status-Pre--Alpha-orange.svg)](#roadmap)
[![Platforms](https://img.shields.io/badge/Platforms-macOS%20%7C%20Windows%20%7C%20Linux%20%7C%20iOS%20%7C%20Android-blue.svg)](#platform-support)

---

## Why xQcode?

Traditional IDEs assume a human typing lines of code one file at a time. **xQcode** is built for **Rage Engineering** — high-velocity, outcome-driven AI software engineering:

- **Direct the outcome, not the boilerplate.** Yell a terse goal, voice-prompt a design feel, or fire off shorthand commands (`swarm`, `mega cook`, `effort max`, `I overcooked`, `delete half`) — the swarm owns architecture, git worktrees, builds, and execution.
- **Never trust "it works."** Every agent must boot the runtime, run adversarial checks, prove implicit invariants, capture replay seeds, and turn every scuffed bug into a permanent property test.
- **Cook across every frontier model at once.** Run **Antigravity (`agy`)**, **Claude Code**, **OpenAI Codex**, **Pi**, and **OpenCode** side by side with equal first-class support, pit them in Best-of-N tournaments, or fire a stalling model and recruit another with lossless handoff.
- **Close your laptop, keep the swarm cooking.** A persistent background daemon keeps every agent, terminal, and swarm alive locally or on remote servers via SSH and Tailscale — just like Rex.

---

## Core Features

### 1. Unified Dual-Mode Sessions (GUI + Rex-Style Terminal)
Create any session in the same sidebar as either:
- **GUI Agent Session** — Rich structured chat, inline diffs, tool-call approvals, attention inbox, and artifact previews (like Antigravity Desktop / Claude Desktop).
- **Integrated Terminal Session** — A first-class native terminal session (inspired by Superlogical's Rex) where you can launch `agy`, `claude`, `codex`, `pi`, `opencode`, or any shell directly inside xQcode.
- **Live Agent State Across Both Modes** — Native support for **OSC 7501** (Program Status Protocol: `idle`, `working`, `blocked`, `done`, `error`) and **OSC 7577** (signed session resume across restarts) alongside structured JSON/ACP event streams.

### 2. Multi-Provider Agent Harness
Treat every coding agent as an equal, first-class, swappable execution engine under one unified control plane:
- **Antigravity (`agy` CLI & Python SDK)** — Interactive PTY + programmatic streaming (thoughts, tool calls, `.agents/` skills, rules, hooks, MCP).
- **Claude Code (`claude`)** — Interactive PTY + programmatic streaming (`claude -p --output-format stream-json`) & ACP.
- **OpenAI Codex (`codex`)** — Interactive PTY + structured execution (`codex exec --json`) & ACP.
- **Pi (`pi`)** — Interactive PTY + native RPC (`pi --mode rpc`) & ACP.
- **OpenCode (`opencode`)** — Interactive PTY + native ACP (`opencode acp`) & headless server (`opencode serve`).

### 3. Unlimited Mega-Swarm Engine & Resource Governor
- **Parallel Fan-Out** — Automatic git worktree isolation per agent so dozens of workers never stomp on each other (and `"I overcooked"` rolls back cleanly in one click).
- **Best-of-N Tournament Cooking** — Spawn N agents to megacook competing versions in parallel, empirically benchmark them, keep the winner, and delete the losers.
- **Adversarial Rat & Fuzz Swarms** — Unleash headless bot/property-test swarms to hunt dupes, crashes, softlocks, and degenerate strategies; archive every failure as a deterministic replay seed.
- **Usage-Limit Auto-Retry & Failover** — Automatically detects provider rate/quota limits (`429`, `529`, `RESOURCE_EXHAUSTED`, rolling window caps), parses reset timestamps or applies jittered exponential backoff, and resumes cleanly inside `xqcd` (even while the GUI is closed) — or fails over to another provider via Lossless Handoff.
- **Adaptive Governor** — Live CPU/RAM/concurrency backpressure and remote worker offload so a 50-agent swarm never melts your machine.

### 4. Persistent Remote Session Daemon (`xqcd`)
- **Detachable Architecture** — The background daemon owns PTYs, agent subprocesses, worktrees, and swarm state. Closing the GUI app or dropping Wi-Fi never kills running work.
- **Anywhere Access** — Connect from macOS, Windows, Linux, iOS, or Android to local or remote Linux/macOS servers over **SSH** or **Tailscale** with automatic remote port forwarding.

### 5. Artifact Studio & Live Usage Telemetry
- **Rich Artifact Previews** — Render Markdown (GFM, KaTeX, Mermaid), single-file interactive HTML, diffs, screenshots, and replay seeds inline.
- **Auto Multi-File Web Server** — Automatically spins up and proxies a scoped local/remote web server when previewing multi-file HTML/JS apps.
- **Burn & Context Gauges** — Real-time context window fill bars, remaining provider quotas, and per-swarm token/cost velocity so you stay in control.

### 6. Universal Skills, Plugins & MCP Hub
- **Install Once, Share Everywhere** — Manage Skills (`SKILL.md`), Rules, Plugins, Hooks, and MCP servers in one registry and automatically sync them across **Antigravity**, **Claude Code**, **OpenAI Codex**, **Pi**, and **OpenCode**.
- **Preloaded Rage Engineering Mega Skills** — Every session can tap directly into xQcode's distilled skill pack.

### 7. Voice-First Audio Input
- **Push-to-Talk & Continuous Dictation** — Speak directly to your swarm from desktop or mobile.
- **Spellcaster Normalizer** — Domain-aware post-processing that understands rapid-fire shorthand, technical hotwords, and model routing commands (e.g., normalizing voice transcripts like *"Astrid"* -> *"Astra'd"*).

### 8. Extensible Plugin & Overlay Architecture
- **VS Code-Grade Extensibility** — Add custom sidebar panels, artifact viewers, status gauges, and commands.
- **Typed Lifecycle Overlays** — Hook directly into core ADE operations (`prompt.before_dispatch`, `model.before_route`, `tool.before_execute`, `swarm.before_spawn`, `session.before_stop`, and more) via sandboxed **WebAssembly (WIT)** plugins or out-of-process hooks/sidecars. Return structured verdicts (`Continue`, `Modify`, `ShortCircuit`, `Deny`, `AskUser`, `ForceContinue`) to control whether and how core logic proceeds.

---

## Architecture at a Glance

```text
+-------------------------------------------------------------------+
|               xQcode Client (Desktop & Mobile UI)                 |
|  macOS (first) · Windows · Linux (Ubuntu) · iOS · Android         |
|  [ GUI Chat & Swarm ] [ Integrated Terminal ] [ Artifacts & Voice]|
+---------------------------------+---------------------------------+
                                  | Local Socket / SSH / Tailscale
                                  v
+-------------------------------------------------------------------+
|             xqcd — Persistent Session & Swarm Daemon              |
|  PTY Multiplexer (OSC 7501/7577) · Git Worktree Swarm Engine      |
|  Universal Skills/MCP Hub · Overlay Plugin Pipeline (Wasm + RPC)  |
|  Artifact Dev Server · Context & Quota Telemetry                  |
+---------------------------------+---------------------------------+
                                  | ACP + Native Harness Drivers
          +---------------+-------+-------+---------------+
          v               v               v               v
   Antigravity (agy)  Claude Code   OpenAI Codex    Pi / OpenCode
```

---

## Tech Stack

Built for native 120fps speed and zero Electron bloat across every device:

- **Core Engine & Persistent Daemon (`xqcd`):** Pure **Rust** (`tokio`, `portable-pty`, `OSC 7501`/`7577`, SQLite WAL, Git worktree orchestrator, local artifact dev server)
- **Desktop GUI (macOS first → Ubuntu Linux & Windows):** **Rust + GPUI** (GPU-accelerated Metal / Vulkan / DirectX UI + native GPU terminal rendering, with OS-native WebView scoped strictly to HTML/web artifact previews)
- **Mobile Clients (iOS & Android):** Shared Rust core via **UniFFI** + native **SwiftUI** (iOS/iPadOS) and **Kotlin Jetpack Compose** (Android)
- **Plugins & Overlays:** In-process **WebAssembly (`wasmtime` + WIT)** for sub-millisecond sandboxed overlays (authorable in Rust, TypeScript, Python, Go, or Zig) + out-of-process JSON-RPC / `hooks.json` & optional **Python** sidecars (for the Antigravity Python SDK & eval tooling)
- **Remote Connectivity:** **SSH** + **Tailscale** (CLI/Serve first, embedded `tsnet` QR pairing in Phase 3)

---

## Bundled Rage Engineering Mega Skills

xQcode dogfoods its own distilled methodology under [`.agents/skills/`](./.agents/skills/) — automatically discoverable by Antigravity and portable across Claude Code, Codex, Pi, and OpenCode:

| Skill | Purpose |
| :--- | :--- |
| [`rage-engineering`](./.agents/skills/rage-engineering/SKILL.md) | Master Spellcaster & Book protocol, shorthand command lexicon, voice normalization, and lossless cross-model handoff. |
| [`mega-swarm`](./.agents/skills/mega-swarm/SKILL.md) | Parallel fan-out, Best-of-N Tournament Megacooking, Adversarial Rat/Fuzz Swarms, cross-model red-teaming, git worktree isolation, and adaptive resource governance. |
| [`empirical-verify`](./.agents/skills/empirical-verify/SKILL.md) | "Stop telling me it works" proof ladder, implicit invariant proving (`effort max`), counterexample hunting, and permanent bug-to-property-test ratcheting. |
| [`ruthless-simplify`](./.agents/skills/ruthless-simplify/SKILL.md) | Worst-case stress profiling (120fps / high-throughput budgets) followed by aggressive deletion of dead code, premature abstractions, and AI monolith bloat. |

**Bundled Lifecycle Hook:** [`.agents/hooks.json`](./.agents/hooks.json) wires [`quota_retry.py`](./.agents/hooks/quota_retry.py) into Antigravity's `Stop` hook so workspace sessions automatically detect `429`/`529`/`RESOURCE_EXHAUSTED`/usage-limit stops, respect parsed reset durations or bounded exponential backoff, and resume cleanly without looping on auth errors or user cancellations.

---

## Quickstart: Build & Run

### Prerequisites
- **Rust** (Edition 2024 toolchain via `rustup`)
- **macOS** (first target): Xcode + Xcode Command Line Tools (`xcode-select --install`). On Xcode 26+, the Metal compiler used by `gpui` is a separate downloadable component — install it once with:
  ```bash
  xcodebuild -downloadComponent MetalToolchain && xcrun --kill-cache
  ```
- **Ubuntu Linux**: `libxkbcommon-dev`, `libxkbcommon-x11-dev`, `libwayland-dev`, `libxcb1-dev`, `libvulkan-dev`, `libfontconfig1-dev`, `libssl-dev`, `pkg-config`
- **Optional Python Sidecar & Quota Hook**: Python 3.10+

### 1. Build or Install

This repository is a Cargo workspace with separate crates for the CLI, daemon, desktop app, and mobile FFI.

```bash
# Install binaries into ~/.cargo/bin (pick only what you need)
cargo install --path crates/xqcode-cli --locked      # installs `xqc` (lightweight, no GPUI/Metal)
cargo install --path crates/xqcd --locked            # installs `xqcd` daemon (no GPUI/Metal)
cargo install --path crates/xqcode-desktop --locked  # installs `xqcode-desktop` (requires Metal on macOS)

# Or build the entire workspace locally
cargo build --release --workspace
```

This builds the three core executables plus shared libraries:
- `target/release/xqcd` — Persistent session, PTY, swarm, artifact server, and quota auto-retry daemon
- `target/release/xqc` — Scriptable CLI client (local Unix socket or remote `--ssh user@host`)
- `target/release/xqcode-desktop` — Native GPUI desktop client (3-pane Attention Inbox, GUI Chat + integrated Alacritty terminal, Artifacts/Swarm/Telemetry/Hub)
- `xqcode-ffi` — UniFFI mobile bridge (`staticlib`/`cdylib`) for SwiftUI (iOS) and Kotlin Compose (Android)

### 2. Start the Persistent Daemon (`xqcd`)

```bash
# Start xqcd locally (defaults to ~/.xqcode/xqcd.sock and ~/.xqcode/ledger.db)
./target/release/xqcd serve

# Or launch detached via the CLI
./target/release/xqc daemon start
```

### 3. Drive Sessions & Swarms from the CLI (`xqc`)

```bash
# Check daemon health and installed coding agent providers
./target/release/xqc status
./target/release/xqc providers

# Launch a persistent integrated terminal session (survives client disconnects)
./target/release/xqc new --mode term --agent shell --label dev-shell -- /bin/zsh
./target/release/xqc send <session-id> "cargo test"
./target/release/xqc capture <session-id>

# Launch a GUI agent session with any equal-priority provider (agy, claude, codex, pi, opencode, or mock)
./target/release/xqc new --mode gui --agent claude --label feature-cook --quota-policy wait
./target/release/xqc send <session-id> "Implement the parser and prove all invariants"
./target/release/xqc handoff <session-id> --to codex --reason "cross-model review"

# Launch a git-worktree Best-of-N tournament swarm and roll back cleanly if overcooked
./target/release/xqc swarm start "Cook 3 approaches in parallel" --pattern tournament --versions 3 --agents agy,claude,codex
./target/release/xqc swarm overcooked <swarm-id>

# Sync shared .agents/skills/ across all provider directories
./target/release/xqc skills sync

# Attach to a remote xqcd daemon over SSH stdio tunneling
./target/release/xqc --ssh user@remote-box status
```

### 4. Launch Desktop GUI or Bundle macOS `.app`

```bash
# Run desktop app directly (connects to running xqcd or launches in standalone mode)
./target/release/xqcode-desktop

# On macOS: build a self-contained target/macos/xQcode.app bundle (desktop + xqcd + xqc)
./scripts/bundle-macos.sh
open target/macos/xQcode.app
```

### 5. Run Verification Suites

```bash
# Full Rust workspace unit, property, UI, and adversarial E2E rat-swarm tests
cargo test --workspace

# Antigravity Stop-hook usage-limit auto-retry tests
python3 .agents/hooks/test_quota_retry.py -v

# Optional Python sidecar tests
python3 sidecars/xqcode-py/test_sidecar.py -v
```

---

## Platform Support & Roadmap

### Platform Support
- **Phase 1 (First Target):** macOS (Apple Silicon & Intel) GPUI client + `xqcd` daemon (macOS & Linux)
- **Phase 2:** Linux (Ubuntu) & Windows GPUI desktop clients
- **Phase 3:** Native iOS (SwiftUI) & Android (Kotlin Compose) companion clients via UniFFI

### Roadmap
- [x] **Phase 0 — Methodology, Mega Skills & Quota Hook:** Distill Rage Engineering workflow into portable `.agents/skills/` and ship Antigravity usage-limit auto-retry hook (`.agents/hooks.json`)
- [x] **Phase 1 — Core Daemon, CLI & GPUI Desktop MVP:** Persistent Rust `xqcd` daemon, OSC 7501/7577/7 terminal mode (`portable-pty` + `alacritty_terminal`), GUI sessions, equal-priority adapters (`agy`, `claude`, `codex`, `pi`, `opencode`, `mock`), daemon-level usage-limit auto-retry & failover, ArtifactServer (Markdown, HTML, multi-file web apps), SSH stdio + Tailscale peer discovery, and macOS `.app` packager (`scripts/bundle-macos.sh`)
- [x] **Phase 2 — Mega-Swarm, Overlays & Universal Hub:** Git worktree swarm engine with zero-orphan `OvercookedRollback`, live context/quota/cost telemetry, cross-provider `.agents/skills` sync (`SyncHub`), Wasmtime fuel-metered + sidecar overlay pipeline, Spellcaster voice/shorthand normalizer, and UniFFI mobile bridge (`xqcode-ffi`)
- [x] **Phase 3 — Live Voice Capture, Tailscale Fleet & Cryptographic QR Pairing, Split Panes, Shepherd & Party Mode:** On-device Whisper/audio capture wiring (`xqc voice` + Composer push-to-talk `⌘⇧V`), pure-Rust ISO-18004 QR pairing + single-use bearer-authenticated mobile HTTP API + UniFFI mobile pairing exports, horizontal/vertical mixed Chat+Terminal split panes with draggable dividers, **Shepherd** app-wide root assistant + **One-for-All** shared MCP/skills/memory + 37-tool `xqc-mcp` server, toggleable per-thread **Party Mode**, and formal TLA+ (`tlc2.TLC`) + live desktop/CLI cloud video verification
- [ ] **Phase 4 — Full Cross-Platform Rollout:** Signed macOS/Ubuntu/Windows releases, plus native iOS (SwiftUI) and Android (Kotlin Compose) companion apps

---

## Inspiration & Standards

- **Persistent Terminal Architecture:** Superlogical's Rex (`OSC 7501` Program Status Protocol, `OSC 7577` Program Resume Protocol, decoupled PTY streaming)
- **Agent Interoperability:** [Agent Client Protocol (ACP)](https://agentclientprotocol.com/) and [Model Context Protocol (MCP)](https://modelcontextprotocol.io/)

---

## License

MIT License — see [LICENSE](./LICENSE) for details.
