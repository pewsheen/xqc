//! Executable exhaustive BFS state-space model checker and SQLite `Ledger`
//! differential trace verifier corresponding to `docs/spec/XqcodeStateMachine.tla`.

use crate::ledger::Ledger;
use chrono::Utc;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::PathBuf;
use tempfile::TempDir;
use uuid::Uuid;
use xqcode_proto::{
    AgentKind, AgentState, KnowledgeMode, MemoryEntry, OneForAllConfig, QuotaPolicy, SessionId,
    SessionInfo, SessionMode, SessionRole, UsageTelemetry, new_id,
};

const MAX_SESSIONS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Lifecycle {
    Unused,
    Active,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ModelRole {
    Standard,
    Orchestrator,
    Worker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SessionSlot {
    lifecycle: Lifecycle,
    role: ModelRole,
    parent: Option<u8>,
    die_with_parent: bool,
    knowledge_mode: KnowledgeMode,
    working: bool,
}

impl SessionSlot {
    const fn unused() -> Self {
        Self {
            lifecycle: Lifecycle::Unused,
            role: ModelRole::Standard,
            parent: None,
            die_with_parent: false,
            knowledge_mode: KnowledgeMode::OneForAll,
            working: false,
        }
    }

    const fn closed() -> Self {
        Self {
            lifecycle: Lifecycle::Closed,
            role: ModelRole::Standard,
            parent: None,
            die_with_parent: false,
            knowledge_mode: KnowledgeMode::OneForAll,
            working: false,
        }
    }
}

/// Finite state-machine representation of Part 1 of `docs/spec/XqcodeStateMachine.tla`:
/// daemon session lifecycle, orchestrator/worker `die_with_parent` hierarchy,
/// One-for-All isolation, restart recovery, and clean shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct DaemonModelState {
    slots: [SessionSlot; MAX_SESSIONS],
    one_for_all_enabled: bool,
    shared_memory_mask: u8,
    daemon_running: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DaemonAction {
    CreateSession {
        idx: usize,
        role: ModelRole,
        mode: KnowledgeMode,
    },
    SpawnOrchestratedWorker {
        parent: usize,
        child: usize,
        die_with_parent: bool,
        mode: KnowledgeMode,
    },
    SetSessionWorking {
        idx: usize,
        working: bool,
    },
    KillSession {
        root: usize,
    },
    DaemonRestart,
    ToggleOneForAll,
    SetSessionKnowledgeMode {
        idx: usize,
        mode: KnowledgeMode,
    },
    WriteSharedMemory {
        idx: usize,
    },
    ShutdownClear,
}

impl DaemonModelState {
    const fn init() -> Self {
        Self {
            slots: [SessionSlot::unused(); MAX_SESSIONS],
            one_for_all_enabled: true,
            shared_memory_mask: 0,
            daemon_running: true,
        }
    }

    fn active_mask(&self) -> u8 {
        let mut mask = 0u8;
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.lifecycle == Lifecycle::Active {
                mask |= 1 << i;
            }
        }
        mask
    }

    fn closed_mask(&self) -> u8 {
        let mut mask = 0u8;
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.lifecycle == Lifecycle::Closed {
                mask |= 1 << i;
            }
        }
        mask
    }

    fn effective_shared_knowledge(&self, idx: usize) -> bool {
        self.slots[idx].lifecycle == Lifecycle::Active
            && self.one_for_all_enabled
            && self.slots[idx].knowledge_mode == KnowledgeMode::OneForAll
    }

    fn visible_shared_memory(&self, idx: usize) -> u8 {
        if self.effective_shared_knowledge(idx) {
            self.shared_memory_mask
        } else {
            0
        }
    }

    /// Fixed-point transitive closure of `die_with_parent` descendants rooted at `root`.
    fn cascade_killed_mask(&self, root: usize) -> u8 {
        let mut killed = 1u8 << root;
        for _ in 0..MAX_SESSIONS {
            let mut next = killed;
            for (i, slot) in self.slots.iter().enumerate() {
                if slot.lifecycle == Lifecycle::Active
                    && slot.die_with_parent
                    && let Some(p) = slot.parent
                    && (killed & (1 << p)) != 0
                {
                    next |= 1 << i;
                }
            }
            if next == killed {
                break;
            }
            killed = next;
        }
        killed
    }

    fn assert_invariants(&self) {
        // 1. ClosedNeverResurrects: activeSessions \cap closedSessions = {}
        assert_eq!(
            self.active_mask() & self.closed_mask(),
            0,
            "ClosedNeverResurrects violated: {self:?}"
        );

        // 2. NoOrphanDieWithParent + parent acyclicity
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.lifecycle == Lifecycle::Active && slot.die_with_parent {
                let parent = slot
                    .parent
                    .expect("NoOrphanDieWithParent violated: die_with_parent without parent")
                    as usize;
                assert_ne!(parent, i, "NoOrphanDieWithParent violated: self-parent");
                assert_eq!(
                    self.slots[parent].lifecycle,
                    Lifecycle::Active,
                    "NoOrphanDieWithParent violated: active die_with_parent child {i} has non-active parent {parent} in {self:?}"
                );
            }
            if slot.lifecycle == Lifecycle::Active {
                // Verify parent chain is strictly acyclic.
                let mut cur = slot.parent;
                let mut hops = 0usize;
                while let Some(p) = cur {
                    hops += 1;
                    assert!(hops <= MAX_SESSIONS, "parent cycle detected in {self:?}");
                    cur = self.slots[p as usize].parent;
                }
            }
        }

        // 3. OneForAllStrictIsolation:
        // Effective shared-knowledge visibility is TRUE iff oneForAllEnabled /\ knowledgeMode[s] = OneForAll.
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.lifecycle == Lifecycle::Active {
                let expected =
                    self.one_for_all_enabled && slot.knowledge_mode == KnowledgeMode::OneForAll;
                assert_eq!(
                    self.effective_shared_knowledge(i),
                    expected,
                    "OneForAllStrictIsolation visibility mismatch on session {i}: {self:?}"
                );
                if slot.knowledge_mode == KnowledgeMode::Own {
                    assert!(
                        !self.effective_shared_knowledge(i),
                        "OneForAllStrictIsolation leaked to Own session {i}: {self:?}"
                    );
                    assert_eq!(
                        self.visible_shared_memory(i),
                        0,
                        "Shared memory leaked to Own session {i}: {self:?}"
                    );
                }
                if !self.one_for_all_enabled {
                    assert!(
                        !self.effective_shared_knowledge(i),
                        "OneForAllStrictIsolation leaked when master switch OFF: {self:?}"
                    );
                    assert_eq!(
                        self.visible_shared_memory(i),
                        0,
                        "Shared memory leaked when master switch OFF: {self:?}"
                    );
                }
            }
        }

        // 4. CleanShutdown: ~daemonRunning => activeSessions = {}
        if !self.daemon_running {
            assert_eq!(
                self.active_mask(),
                0,
                "CleanShutdown violated: active sessions remain while daemon stopped: {self:?}"
            );
        }
    }

    fn successors(&self) -> Vec<(DaemonAction, Self)> {
        let mut out = Vec::new();

        if self.daemon_running {
            // CreateSession
            for idx in 0..MAX_SESSIONS {
                if self.slots[idx].lifecycle == Lifecycle::Unused {
                    for role in [ModelRole::Standard, ModelRole::Orchestrator] {
                        for mode in [KnowledgeMode::OneForAll, KnowledgeMode::Own] {
                            let mut next = *self;
                            next.slots[idx] = SessionSlot {
                                lifecycle: Lifecycle::Active,
                                role,
                                parent: None,
                                die_with_parent: false,
                                knowledge_mode: mode,
                                working: false,
                            };
                            out.push((DaemonAction::CreateSession { idx, role, mode }, next));
                        }
                    }
                }
            }

            // SpawnOrchestratedWorker
            for parent in 0..MAX_SESSIONS {
                let pslot = self.slots[parent];
                if pslot.lifecycle == Lifecycle::Active
                    && matches!(pslot.role, ModelRole::Orchestrator | ModelRole::Worker)
                {
                    for child in 0..MAX_SESSIONS {
                        if self.slots[child].lifecycle == Lifecycle::Unused {
                            for die_with_parent in [false, true] {
                                for mode in [KnowledgeMode::OneForAll, KnowledgeMode::Own] {
                                    let mut next = *self;
                                    next.slots[child] = SessionSlot {
                                        lifecycle: Lifecycle::Active,
                                        role: ModelRole::Worker,
                                        parent: Some(parent as u8),
                                        die_with_parent,
                                        knowledge_mode: mode,
                                        working: true,
                                    };
                                    out.push((
                                        DaemonAction::SpawnOrchestratedWorker {
                                            parent,
                                            child,
                                            die_with_parent,
                                            mode,
                                        },
                                        next,
                                    ));
                                }
                            }
                        }
                    }
                }
            }

            // SetSessionWorking
            for idx in 0..MAX_SESSIONS {
                if self.slots[idx].lifecycle == Lifecycle::Active {
                    let working = !self.slots[idx].working;
                    let mut next = *self;
                    next.slots[idx].working = working;
                    out.push((DaemonAction::SetSessionWorking { idx, working }, next));
                }
            }

            // KillSession (cascades to die_with_parent children)
            for root in 0..MAX_SESSIONS {
                if self.slots[root].lifecycle == Lifecycle::Active {
                    let killed = self.cascade_killed_mask(root);
                    let mut next = *self;
                    for (i, slot) in next.slots.iter_mut().enumerate() {
                        if (killed & (1 << i)) != 0 {
                            *slot = SessionSlot::closed();
                        } else if slot.lifecycle == Lifecycle::Active
                            && let Some(p) = slot.parent
                            && (killed & (1 << p)) != 0
                        {
                            // Detach surviving non-die_with_parent child.
                            slot.parent = None;
                        }
                    }
                    out.push((DaemonAction::KillSession { root }, next));
                }
            }

            // ToggleOneForAll
            {
                let mut next = *self;
                next.one_for_all_enabled = !next.one_for_all_enabled;
                out.push((DaemonAction::ToggleOneForAll, next));
            }

            // SetSessionKnowledgeMode
            for idx in 0..MAX_SESSIONS {
                if self.slots[idx].lifecycle == Lifecycle::Active {
                    let mode = match self.slots[idx].knowledge_mode {
                        KnowledgeMode::OneForAll => KnowledgeMode::Own,
                        KnowledgeMode::Own => KnowledgeMode::OneForAll,
                    };
                    let mut next = *self;
                    next.slots[idx].knowledge_mode = mode;
                    out.push((DaemonAction::SetSessionKnowledgeMode { idx, mode }, next));
                }
            }

            // WriteSharedMemory (permitted iff effective shared knowledge is enabled)
            for idx in 0..MAX_SESSIONS {
                if self.effective_shared_knowledge(idx) {
                    let bit = 1u8 << idx;
                    if (self.shared_memory_mask & bit) == 0 {
                        let mut next = *self;
                        next.shared_memory_mask |= bit;
                        out.push((DaemonAction::WriteSharedMemory { idx }, next));
                    }
                }
            }

            // ShutdownClear
            {
                let mut next = *self;
                next.daemon_running = false;
                for slot in &mut next.slots {
                    if slot.lifecycle == Lifecycle::Active {
                        *slot = SessionSlot::closed();
                    }
                }
                out.push((DaemonAction::ShutdownClear, next));
            }
        }

        // DaemonRestart (allowed both from running crash/reload and from clean shutdown)
        {
            let mut next = *self;
            next.daemon_running = true;
            for slot in &mut next.slots {
                if slot.lifecycle == Lifecycle::Active {
                    slot.working = false;
                }
            }
            out.push((DaemonAction::DaemonRestart, next));
        }

        out
    }
}

#[derive(Debug, Default)]
struct Part1Witnesses {
    states_explored: usize,
    transitions_checked: usize,
    multi_hop_cascades: usize,
    restarts_resetting_working: usize,
    isolation_blocked_reads: usize,
    shutdown_then_restart_cycles: usize,
}

fn run_part1_exhaustive_bfs() -> Part1Witnesses {
    let init = DaemonModelState::init();
    init.assert_invariants();

    let mut visited: HashSet<DaemonModelState> = HashSet::new();
    let mut queue: VecDeque<DaemonModelState> = VecDeque::new();
    visited.insert(init);
    queue.push_back(init);

    let mut witnesses = Part1Witnesses::default();

    while let Some(state) = queue.pop_front() {
        witnesses.states_explored += 1;
        state.assert_invariants();

        // Track isolation witness: shared memory exists, yet at least one active session sees nothing.
        if state.shared_memory_mask != 0
            && (0..MAX_SESSIONS).any(|i| {
                state.slots[i].lifecycle == Lifecycle::Active && state.visible_shared_memory(i) == 0
            })
        {
            witnesses.isolation_blocked_reads += 1;
        }

        for (action, next) in state.successors() {
            witnesses.transitions_checked += 1;
            next.assert_invariants();

            // Monotonic closed set: once a session is Closed, no transition may ever resurrect it.
            assert_eq!(
                state.closed_mask() & !next.closed_mask(),
                0,
                "Closed session disappeared from closed set on {action:?}: {state:?} -> {next:?}"
            );
            assert_eq!(
                state.closed_mask() & next.active_mask(),
                0,
                "Closed session resurrected on {action:?}: {state:?} -> {next:?}"
            );

            match action {
                DaemonAction::KillSession { root } => {
                    let killed_count = state.cascade_killed_mask(root).count_ones();
                    if killed_count >= 3 {
                        witnesses.multi_hop_cascades += 1;
                    }
                }
                DaemonAction::DaemonRestart => {
                    assert!(next.daemon_running);
                    assert_eq!(next.active_mask(), state.active_mask());
                    assert_eq!(next.closed_mask(), state.closed_mask());
                    for (i, slot) in next.slots.iter().enumerate() {
                        assert!(
                            !slot.working,
                            "DaemonRestart left stale working state on slot {i}"
                        );
                    }
                    if (0..MAX_SESSIONS).any(|i| state.slots[i].working) {
                        witnesses.restarts_resetting_working += 1;
                    }
                    if !state.daemon_running && state.closed_mask() != 0 {
                        witnesses.shutdown_then_restart_cycles += 1;
                    }
                }
                DaemonAction::WriteSharedMemory { idx } => {
                    assert!(
                        state.effective_shared_knowledge(idx),
                        "Unauthorized shared memory write by session {idx}"
                    );
                }
                _ => {}
            }

            if visited.insert(next) {
                queue.push_back(next);
            }
        }
    }

    assert_eq!(witnesses.states_explored, visited.len());
    witnesses
}

#[test]
fn exhaustive_bfs_part1_daemon_and_swarm_invariants() {
    let w = run_part1_exhaustive_bfs();
    assert!(
        w.states_explored >= 10_000,
        "expected thousands of distinct reachable states, got {}",
        w.states_explored
    );
    assert!(
        w.multi_hop_cascades > 0,
        "BFS must exercise 3-session transitive die_with_parent cascades"
    );
    assert!(
        w.restarts_resetting_working > 0,
        "BFS must exercise DaemonRestart resetting stale Working sessions"
    );
    assert!(
        w.isolation_blocked_reads > 0,
        "BFS must exercise One-for-All strict isolation hiding non-empty memory from Own/disabled sessions"
    );
    assert!(
        w.shutdown_then_restart_cycles > 0,
        "BFS must exercise ShutdownClear followed by DaemonRestart without resurrection"
    );
    eprintln!(
        "Part 1 BFS complete: {} distinct reachable states, {} transitions checked, \
         {} 3-session cascades, {} restarts resetting working state, {} isolation states, {} shutdown->restart cycles",
        w.states_explored,
        w.transitions_checked,
        w.multi_hop_cascades,
        w.restarts_resetting_working,
        w.isolation_blocked_reads,
        w.shutdown_then_restart_cycles
    );
}

// -----------------------------------------------------------------------------
// Part 2 Exhaustive BFS: Center Panel Split-Pane Tree & Settings Overlay
// -----------------------------------------------------------------------------

const MAX_PANES: usize = 3;
const PART2_SESSIONS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PaneTreeModelState {
    active_sessions: u8,
    closed_sessions: u8,
    panes_mask: u8,
    focused_pane: u8,
    pane_session: [Option<u8>; MAX_PANES],
    settings_open: bool,
    saved_panes_mask: u8,
    saved_focused_pane: u8,
}

impl PaneTreeModelState {
    const fn init() -> Self {
        Self {
            active_sessions: 0,
            closed_sessions: 0,
            panes_mask: 0b001,
            focused_pane: 0,
            pane_session: [None; MAX_PANES],
            settings_open: false,
            saved_panes_mask: 0b001,
            saved_focused_pane: 0,
        }
    }

    fn assert_invariants(&self) {
        // ClosedNeverResurrects
        assert_eq!(self.active_sessions & self.closed_sessions, 0);
        // FocusedPaneValid: panes /= {} /\ focusedPane \in panes
        assert_ne!(self.panes_mask, 0, "panes set must never be empty");
        assert!(
            (self.panes_mask & (1 << self.focused_pane)) != 0,
            "FocusedPaneValid violated: {self:?}"
        );
        // NoDanglingPaneSession
        for p in 0..MAX_PANES {
            if let Some(s) = self.pane_session[p] {
                assert!(
                    (self.panes_mask & (1 << p)) != 0,
                    "Closed pane {p} retained session binding {s}: {self:?}"
                );
                assert!(
                    (self.active_sessions & (1 << s)) != 0,
                    "NoDanglingPaneSession violated: pane {p} bound to inactive session {s}: {self:?}"
                );
            }
        }
        // SettingsPreservesLayout
        if self.settings_open {
            assert_eq!(
                self.saved_panes_mask, self.panes_mask,
                "SettingsPreservesLayout violated: panes drifted while Settings open"
            );
            assert_eq!(
                self.saved_focused_pane, self.focused_pane,
                "SettingsPreservesLayout violated: focus drifted while Settings open"
            );
            assert!(
                (self.saved_panes_mask & (1 << self.saved_focused_pane)) != 0,
                "SettingsPreservesLayout violated: saved focus invalid"
            );
        }
    }

    fn successors(&self) -> Vec<(bool, Self)> {
        // tuple: (is_close_settings, next_state)
        let mut out = Vec::new();

        // Session Create / Kill (coupled with paneSession cleanup)
        for s in 0..PART2_SESSIONS {
            let bit = 1u8 << s;
            if (self.active_sessions & bit) == 0 && (self.closed_sessions & bit) == 0 {
                let mut next = *self;
                next.active_sessions |= bit;
                out.push((false, next));
            }
            if (self.active_sessions & bit) != 0 {
                let mut next = *self;
                next.active_sessions &= !bit;
                next.closed_sessions |= bit;
                for bound in &mut next.pane_session {
                    if *bound == Some(s as u8) {
                        *bound = None;
                    }
                }
                out.push((false, next));
            }
        }

        if !self.settings_open {
            // SplitPane
            for p in 0..MAX_PANES {
                let bit = 1u8 << p;
                if (self.panes_mask & bit) == 0 {
                    let mut next = *self;
                    next.panes_mask |= bit;
                    next.focused_pane = p as u8;
                    next.pane_session[p] = None;
                    out.push((false, next));
                }
            }

            // ClosePane
            if self.panes_mask.count_ones() > 1 {
                for p in 0..MAX_PANES {
                    let bit = 1u8 << p;
                    if (self.panes_mask & bit) != 0 {
                        let remaining = self.panes_mask & !bit;
                        for nf in 0..MAX_PANES {
                            if (remaining & (1 << nf)) != 0 {
                                let mut next = *self;
                                next.panes_mask = remaining;
                                if next.focused_pane == p as u8 {
                                    next.focused_pane = nf as u8;
                                }
                                next.pane_session[p] = None;
                                out.push((false, next));
                            }
                        }
                    }
                }
            }

            // FocusPane
            for p in 0..MAX_PANES {
                if (self.panes_mask & (1 << p)) != 0 && self.focused_pane != p as u8 {
                    let mut next = *self;
                    next.focused_pane = p as u8;
                    out.push((false, next));
                }
            }

            // BindPaneSession / ClearPaneSession
            for p in 0..MAX_PANES {
                if (self.panes_mask & (1 << p)) != 0 {
                    for s in 0..PART2_SESSIONS {
                        if (self.active_sessions & (1 << s)) != 0
                            && self.pane_session[p] != Some(s as u8)
                        {
                            let mut next = *self;
                            next.pane_session[p] = Some(s as u8);
                            out.push((false, next));
                        }
                    }
                    if self.pane_session[p].is_some() {
                        let mut next = *self;
                        next.pane_session[p] = None;
                        out.push((false, next));
                    }
                }
            }

            // OpenSettings
            let mut next = *self;
            next.settings_open = true;
            next.saved_panes_mask = self.panes_mask;
            next.saved_focused_pane = self.focused_pane;
            out.push((false, next));
        } else {
            // CloseSettings
            let mut next = *self;
            next.settings_open = false;
            next.panes_mask = self.saved_panes_mask;
            next.focused_pane = self.saved_focused_pane;
            out.push((true, next));
        }

        out
    }
}

#[test]
fn exhaustive_bfs_part2_split_pane_tree_invariants() {
    let init = PaneTreeModelState::init();
    init.assert_invariants();

    let mut visited: HashSet<PaneTreeModelState> = HashSet::new();
    let mut queue: VecDeque<PaneTreeModelState> = VecDeque::new();
    visited.insert(init);
    queue.push_back(init);

    let mut transitions = 0usize;
    let mut settings_restores = 0usize;

    while let Some(state) = queue.pop_front() {
        state.assert_invariants();
        for (is_close_settings, next) in state.successors() {
            transitions += 1;
            next.assert_invariants();
            if is_close_settings {
                assert_eq!(next.panes_mask, state.saved_panes_mask);
                assert_eq!(next.focused_pane, state.saved_focused_pane);
                settings_restores += 1;
            }
            if visited.insert(next) {
                queue.push_back(next);
            }
        }
    }

    assert!(
        visited.len() >= 1_000,
        "expected >= 1,000 distinct Part 2 pane-tree states, got {}",
        visited.len()
    );
    assert!(
        settings_restores > 0,
        "BFS must verify Settings open/close layout restoration"
    );
    eprintln!(
        "Part 2 BFS complete: {} distinct reachable states, {} transitions checked, {} Settings restore transitions verified",
        visited.len(),
        transitions,
        settings_restores
    );
}

// -----------------------------------------------------------------------------
// Differential Trace Harness Against Real SQLite `Ledger`
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ShadowSession {
    role: SessionRole,
    parent_id: Option<SessionId>,
    die_with_parent: bool,
    knowledge_mode: KnowledgeMode,
    working: bool,
}

struct DifferentialLedgerHarness {
    _tmp: TempDir,
    db_path: PathBuf,
    ledger: Ledger,
    active: BTreeMap<SessionId, ShadowSession>,
    closed: BTreeSet<SessionId>,
    one_for_all_enabled: bool,
    shared_memory_ids: BTreeSet<Uuid>,
    daemon_running: bool,
    seq: u64,
}

impl DifferentialLedgerHarness {
    fn new() -> Self {
        let tmp = TempDir::new().expect("create temp dir for differential ledger");
        let db_path = tmp.path().join("diff_ledger.db");
        let ledger = Ledger::open(&db_path).expect("open sqlite ledger");
        let default_cfg = OneForAllConfig::default();
        ledger
            .set_one_for_all_config(&default_cfg)
            .expect("persist initial OneForAllConfig");

        Self {
            _tmp: tmp,
            db_path,
            ledger,
            active: BTreeMap::new(),
            closed: BTreeSet::new(),
            one_for_all_enabled: default_cfg.enabled,
            shared_memory_ids: BTreeSet::new(),
            daemon_running: true,
            seq: 0,
        }
    }

    fn make_session_info(
        &mut self,
        role: SessionRole,
        parent_id: Option<SessionId>,
        die_with_parent: bool,
        knowledge_mode: KnowledgeMode,
        working: bool,
    ) -> SessionInfo {
        self.seq += 1;
        let now = Utc::now();
        SessionInfo {
            id: new_id(),
            label: format!("sess-{}", self.seq),
            workspace_path: "/tmp/xqcode-diff".to_string(),
            host: "local".to_string(),
            mode: SessionMode::Gui,
            agent: AgentKind::Claude,
            model: Some("opus".to_string()),
            state: if working {
                AgentState::Working {
                    progress: Some(50),
                    message: Some("running".to_string()),
                }
            } else {
                AgentState::Idle
            },
            role,
            knowledge_mode,
            party_mode: false,
            task_summary: None,
            meeting_orchestrator_id: None,
            parent_id,
            children: vec![],
            die_with_parent,
            worktree_branch: None,
            quota_policy: QuotaPolicy::WaitAndRetry,
            telemetry: UsageTelemetry::default(),
            cwd: None,
            resume_command: None,
            plan: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }

    fn create_session(&mut self, role: SessionRole, knowledge_mode: KnowledgeMode) -> SessionId {
        assert!(self.daemon_running);
        let info = self.make_session_info(role, None, false, knowledge_mode, false);
        let id = info.id;
        self.ledger.upsert_session(&info).expect("upsert session");
        self.active.insert(
            id,
            ShadowSession {
                role,
                parent_id: None,
                die_with_parent: false,
                knowledge_mode,
                working: false,
            },
        );
        self.verify_against_ledger();
        id
    }

    fn spawn_worker(
        &mut self,
        parent_id: SessionId,
        die_with_parent: bool,
        knowledge_mode: KnowledgeMode,
    ) -> SessionId {
        assert!(self.daemon_running);
        assert!(self.active.contains_key(&parent_id));
        let worker = self.make_session_info(
            SessionRole::Worker,
            Some(parent_id),
            die_with_parent,
            knowledge_mode,
            true,
        );
        let worker_id = worker.id;
        self.ledger.upsert_session(&worker).expect("upsert worker");

        // Record child on parent in real Ledger just as xqcd does.
        let mut parent_info = self
            .ledger
            .get_session(parent_id)
            .expect("get parent")
            .expect("parent exists");
        parent_info.children.push(worker_id);
        parent_info.updated_at = Utc::now();
        self.ledger
            .upsert_session(&parent_info)
            .expect("update parent children");

        self.active.insert(
            worker_id,
            ShadowSession {
                role: SessionRole::Worker,
                parent_id: Some(parent_id),
                die_with_parent,
                knowledge_mode,
                working: true,
            },
        );
        self.verify_against_ledger();
        worker_id
    }

    fn toggle_one_for_all(&mut self) {
        assert!(self.daemon_running);
        let mut cfg = self
            .ledger
            .get_one_for_all_config()
            .expect("read one_for_all_config");
        cfg.enabled = !cfg.enabled;
        self.ledger
            .set_one_for_all_config(&cfg)
            .expect("persist one_for_all_config");
        self.one_for_all_enabled = cfg.enabled;
        self.verify_against_ledger();
    }

    fn set_knowledge_mode(&mut self, sid: SessionId, mode: KnowledgeMode) {
        assert!(self.daemon_running);
        let mut info = self
            .ledger
            .get_session(sid)
            .expect("get session")
            .expect("session exists");
        info.knowledge_mode = mode;
        info.updated_at = Utc::now();
        self.ledger.upsert_session(&info).expect("upsert session");
        self.active.get_mut(&sid).expect("shadow").knowledge_mode = mode;
        self.verify_against_ledger();
    }

    fn write_memory_from(&mut self, sid: SessionId) -> bool {
        assert!(self.daemon_running);
        let cfg = self
            .ledger
            .get_one_for_all_config()
            .expect("get one_for_all_config");
        let info = self
            .ledger
            .get_session(sid)
            .expect("get session")
            .expect("session exists");
        let allowed = cfg.effective_mode(&info) == KnowledgeMode::OneForAll;
        let expected_allowed = self.one_for_all_enabled
            && self.active[&sid].knowledge_mode == KnowledgeMode::OneForAll;
        assert_eq!(allowed, expected_allowed);
        if !allowed {
            return false;
        }

        self.seq += 1;
        let now = Utc::now();
        let entry = MemoryEntry {
            id: new_id(),
            key: format!("fact-{}", self.seq),
            content: format!("shared-knowledge-{}", self.seq),
            tags: vec!["diff".to_string()],
            workspace_path: Some("/tmp/xqcode-diff".to_string()),
            source_session_id: Some(sid),
            source_agent: Some(info.agent),
            created_at: now,
            updated_at: now,
        };
        let id = entry.id;
        self.ledger.upsert_memory(&entry).expect("upsert memory");
        self.shared_memory_ids.insert(id);
        self.verify_against_ledger();
        true
    }

    fn kill_session(&mut self, root_id: SessionId) -> Vec<SessionId> {
        assert!(self.daemon_running);
        // Perform the exact BFS die_with_parent cascade against real Ledger rows.
        let sessions = self.ledger.list_sessions().expect("list sessions");
        let by_id: BTreeMap<SessionId, SessionInfo> =
            sessions.into_iter().map(|s| (s.id, s)).collect();

        let mut killed = Vec::new();
        let mut killed_set = BTreeSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(root_id);

        while let Some(sid) = queue.pop_front() {
            if !killed_set.insert(sid) {
                continue;
            }
            let Some(session) = by_id.get(&sid) else {
                continue;
            };
            self.ledger.delete_session(sid).expect("delete session");
            killed.push(sid);

            for child_id in &session.children {
                if by_id
                    .get(child_id)
                    .is_some_and(|child| child.die_with_parent)
                {
                    queue.push_back(*child_id);
                }
            }
            for candidate in by_id.values() {
                if candidate.parent_id == Some(sid) && candidate.die_with_parent {
                    queue.push_back(candidate.id);
                }
            }
        }

        // Detach surviving parents/children referencing killed IDs in Ledger & shadow.
        for remaining in self.ledger.list_sessions().expect("list surviving") {
            let mut updated = remaining.clone();
            let mut changed = false;
            if let Some(pid) = updated.parent_id
                && killed_set.contains(&pid)
            {
                updated.parent_id = None;
                changed = true;
            }
            let orig_len = updated.children.len();
            updated.children.retain(|cid| !killed_set.contains(cid));
            if updated.children.len() != orig_len {
                changed = true;
            }
            if changed {
                updated.updated_at = Utc::now();
                self.ledger
                    .upsert_session(&updated)
                    .expect("update detached survivor");
            }
        }

        for sid in &killed {
            self.active.remove(sid);
            self.closed.insert(*sid);
        }
        for shadow in self.active.values_mut() {
            if let Some(pid) = shadow.parent_id
                && killed_set.contains(&pid)
            {
                shadow.parent_id = None;
            }
        }

        self.verify_against_ledger();
        killed
    }

    fn daemon_restart_reopen_ledger(&mut self) {
        // Reopen SQLite from disk, simulating full daemon process restart.
        let reopened = Ledger::open(&self.db_path).expect("reopen sqlite ledger");
        self.ledger = reopened;
        self.daemon_running = true;

        // Reset stale AgentState::Working -> AgentState::Idle on startup (exact xqcd recovery).
        let persisted = self.ledger.list_sessions().expect("list persisted");
        for mut session in persisted {
            if matches!(session.state, AgentState::Working { .. }) {
                session.state = AgentState::Idle;
                session.updated_at = Utc::now();
                self.ledger
                    .upsert_session(&session)
                    .expect("reset stale working state");
            }
        }
        for shadow in self.active.values_mut() {
            shadow.working = false;
        }

        self.verify_against_ledger();
    }

    fn shutdown_clear(&mut self) {
        assert!(self.daemon_running);
        self.ledger
            .clear_all_sessions()
            .expect("clear all sessions");
        for sid in self.active.keys().copied() {
            self.closed.insert(sid);
        }
        self.active.clear();
        self.daemon_running = false;
        self.verify_against_ledger();
    }

    fn visible_memories_for(&self, session: &SessionInfo, cfg: &OneForAllConfig) -> Vec<Uuid> {
        if cfg.effective_mode(session) == KnowledgeMode::OneForAll {
            self.ledger
                .list_memories(None, Some(&session.workspace_path), 100)
                .expect("list memories")
                .into_iter()
                .map(|m| m.id)
                .collect()
        } else {
            Vec::new()
        }
    }

    fn verify_against_ledger(&self) {
        let persisted = self.ledger.list_sessions().expect("list ledger sessions");
        let cfg = self
            .ledger
            .get_one_for_all_config()
            .expect("get ledger one_for_all_config");

        assert_eq!(cfg.enabled, self.one_for_all_enabled);

        // Exact active set match.
        let persisted_ids: BTreeSet<SessionId> = persisted.iter().map(|s| s.id).collect();
        let expected_ids: BTreeSet<SessionId> = self.active.keys().copied().collect();
        assert_eq!(
            persisted_ids, expected_ids,
            "Ledger active sessions diverged from shadow model"
        );

        // Invariant 1: ClosedNeverResurrects
        for closed_id in &self.closed {
            assert!(
                !persisted_ids.contains(closed_id),
                "ClosedNeverResurrects violated in SQLite Ledger: {closed_id} reappeared"
            );
            assert!(
                self.ledger
                    .get_session(*closed_id)
                    .expect("get closed")
                    .is_none(),
                "Closed session {closed_id} still queryable in Ledger"
            );
        }

        // Invariant 4: CleanShutdown
        if !self.daemon_running {
            assert!(
                persisted.is_empty(),
                "CleanShutdown violated in SQLite Ledger"
            );
        }

        // Verify per-session invariants & One-for-All strict isolation on real persisted rows.
        for session in &persisted {
            let shadow = &self.active[&session.id];
            assert_eq!(session.role, shadow.role);
            assert_eq!(session.parent_id, shadow.parent_id);
            assert_eq!(session.die_with_parent, shadow.die_with_parent);
            assert_eq!(session.knowledge_mode, shadow.knowledge_mode);
            assert_eq!(
                matches!(session.state, AgentState::Working { .. }),
                shadow.working
            );

            // Invariant 2: NoOrphanDieWithParent
            if session.die_with_parent {
                let pid = session
                    .parent_id
                    .expect("die_with_parent session missing parent_id in Ledger");
                assert!(
                    persisted_ids.contains(&pid),
                    "NoOrphanDieWithParent violated in SQLite Ledger: child {} has dead parent {}",
                    session.id,
                    pid
                );
            }

            // Invariant 3: OneForAllStrictIsolation
            let effective_one_for_all = cfg.effective_mode(session) == KnowledgeMode::OneForAll;
            let expected_effective =
                self.one_for_all_enabled && session.knowledge_mode == KnowledgeMode::OneForAll;
            assert_eq!(
                effective_one_for_all, expected_effective,
                "OneForAllStrictIsolation mismatch on session {}",
                session.id
            );

            let visible: BTreeSet<Uuid> = self
                .visible_memories_for(session, &cfg)
                .into_iter()
                .collect();
            if expected_effective {
                assert_eq!(
                    visible, self.shared_memory_ids,
                    "OneForAll session should see all persisted shared memories"
                );
            } else {
                assert!(
                    visible.is_empty(),
                    "Shared memory leaked to isolated session {} (mode={:?}, global_enabled={})",
                    session.id,
                    session.knowledge_mode,
                    self.one_for_all_enabled
                );
            }
        }
    }
}

#[test]
fn ledger_differential_trace_scenario_lifecycle_cascade_and_isolation() {
    let mut h = DifferentialLedgerHarness::new();

    // 1. Create Orchestrator (OneForAll) and isolated Standard session (Own).
    let orch = h.create_session(SessionRole::Orchestrator, KnowledgeMode::OneForAll);
    let isolated = h.create_session(SessionRole::Standard, KnowledgeMode::Own);

    // 2. Build swarm hierarchy:
    //    orch -> worker_dwp (die_with_parent = true, OneForAll)
    //         -> grandchild_dwp (die_with_parent = true, OneForAll)
    //    orch -> worker_detached (die_with_parent = false, OneForAll)
    let worker_dwp = h.spawn_worker(orch, true, KnowledgeMode::OneForAll);
    let grandchild_dwp = h.spawn_worker(worker_dwp, true, KnowledgeMode::OneForAll);
    let worker_detached = h.spawn_worker(orch, false, KnowledgeMode::OneForAll);

    // 3. Write shared memory from OneForAll session; verify Own session cannot write or read it.
    assert!(h.write_memory_from(orch));
    assert!(!h.write_memory_from(isolated));

    // 4. Toggle One-for-All OFF -> verify even OneForAll sessions are isolated & cannot write.
    h.toggle_one_for_all();
    assert!(!h.write_memory_from(orch));

    // 5. Toggle One-for-All back ON -> write another memory from worker.
    h.toggle_one_for_all();
    assert!(h.write_memory_from(worker_dwp));

    // 6. Kill parent orchestrator -> transitive cascade kills orch, worker_dwp, grandchild_dwp,
    //    while worker_detached and isolated survive.
    let killed = h.kill_session(orch);
    let killed_set: BTreeSet<SessionId> = killed.into_iter().collect();
    assert_eq!(
        killed_set,
        BTreeSet::from([orch, worker_dwp, grandchild_dwp])
    );
    assert!(h.active.contains_key(&worker_detached));
    assert!(h.active.contains_key(&isolated));
    assert_eq!(h.active[&worker_detached].parent_id, None);

    // 7. Reopen SQLite Ledger from disk (DaemonRestart):
    //    - Zero resurrection of killed hierarchy
    //    - Stale working state on worker_detached reset to Idle
    //    - Shared memories persist and remain strictly isolated from `isolated`
    h.daemon_restart_reopen_ledger();
    assert!(!h.active[&worker_detached].working);

    // 8. Clean shutdown + reopen -> zero active sessions, zero resurrection.
    h.shutdown_clear();
    h.daemon_restart_reopen_ledger();
    assert!(h.active.is_empty());
}

/// Deterministic XorShift64 PRNG so randomized differential traces are 100% reproducible.
struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

#[test]
fn ledger_randomized_multi_step_differential_trace() {
    let mut total_steps = 0usize;
    let mut total_reopens = 0usize;
    let mut total_kills = 0usize;

    for seed in 1u64..=24 {
        let mut rng = XorShift64(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA5A5_5A5A);
        let mut h = DifferentialLedgerHarness::new();

        for _step in 0..35 {
            total_steps += 1;
            if !h.daemon_running {
                h.daemon_restart_reopen_ledger();
                total_reopens += 1;
                continue;
            }

            let op = rng.range(9);
            match op {
                0 | 1 => {
                    // Create Standard or Orchestrator session (cap active set at 6 to keep traces dense).
                    if h.active.len() < 6 {
                        let role = if rng.range(2) == 0 {
                            SessionRole::Orchestrator
                        } else {
                            SessionRole::Standard
                        };
                        let mode = if rng.range(2) == 0 {
                            KnowledgeMode::OneForAll
                        } else {
                            KnowledgeMode::Own
                        };
                        h.create_session(role, mode);
                    }
                }
                2 | 3 => {
                    // Spawn orchestrated worker under an active Orchestrator or Worker.
                    let parents: Vec<SessionId> = h
                        .active
                        .iter()
                        .filter(|(_, s)| {
                            matches!(s.role, SessionRole::Orchestrator | SessionRole::Worker)
                        })
                        .map(|(id, _)| *id)
                        .collect();
                    if !parents.is_empty() && h.active.len() < 6 {
                        let parent = parents[rng.range(parents.len())];
                        let dwp = rng.range(2) == 0;
                        let mode = if rng.range(2) == 0 {
                            KnowledgeMode::OneForAll
                        } else {
                            KnowledgeMode::Own
                        };
                        h.spawn_worker(parent, dwp, mode);
                    }
                }
                4 => {
                    h.toggle_one_for_all();
                }
                5 => {
                    let ids: Vec<SessionId> = h.active.keys().copied().collect();
                    if !ids.is_empty() {
                        let sid = ids[rng.range(ids.len())];
                        let next_mode = match h.active[&sid].knowledge_mode {
                            KnowledgeMode::OneForAll => KnowledgeMode::Own,
                            KnowledgeMode::Own => KnowledgeMode::OneForAll,
                        };
                        h.set_knowledge_mode(sid, next_mode);
                    }
                }
                6 => {
                    let ids: Vec<SessionId> = h.active.keys().copied().collect();
                    if !ids.is_empty() {
                        let sid = ids[rng.range(ids.len())];
                        let _ = h.write_memory_from(sid);
                    }
                }
                7 => {
                    let ids: Vec<SessionId> = h.active.keys().copied().collect();
                    if !ids.is_empty() {
                        let sid = ids[rng.range(ids.len())];
                        h.kill_session(sid);
                        total_kills += 1;
                    }
                }
                8 => {
                    if rng.range(3) == 0 {
                        h.shutdown_clear();
                    } else {
                        h.daemon_restart_reopen_ledger();
                        total_reopens += 1;
                    }
                }
                _ => unreachable!(),
            }
        }

        // Always finish every seed with a real disk reopen to verify durability + zero resurrection.
        h.daemon_restart_reopen_ledger();
        total_reopens += 1;
    }

    assert_eq!(total_steps, 24 * 35);
    assert!(total_reopens >= 24);
    assert!(total_kills > 0);
}
