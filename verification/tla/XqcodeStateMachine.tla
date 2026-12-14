------------------------ MODULE XqcodeStateMachine ------------------------
(*
 * Formal TLA+ specification for xQcode's critical state machines:
 *   Part 1: Daemon Session Lifecycle, Swarm Hierarchy (`dieWithParent`
 *           cascades), One-for-All Knowledge Isolation, Restart & Shutdown.
 *   Part 2: Center Panel Split-Pane Tree, Session Bindings & Settings Overlay.
 *
 * Run with TLC:
 *   java -cp tla2tools.jar tlc2.TLC -config docs/spec/XqcodeStateMachine.cfg \
 *       docs/spec/XqcodeStateMachine.tla
 *)

EXTENDS FiniteSets, Naturals, TLC

CONSTANTS
    Sessions,   \* Finite set of session identifiers (e.g. {s1, s2, s3})
    Panes,      \* Finite set of center-panel pane identifiers (e.g. {p1, p2, p3})
    None        \* Sentinel model value denoting absence of a session/parent

ASSUME
    /\ Sessions /= {}
    /\ Panes /= {}
    /\ None \notin Sessions
    /\ None \notin Panes
    /\ Sessions \cap Panes = {}

Roles == {"Standard", "Orchestrator", "Worker"}
KnowledgeModes == {"OneForAll", "Own"}
OptSession == Sessions \cup {None}

VARIABLES
    \* Part 1: Daemon Session, Swarm Hierarchy, One-for-All Isolation & Shutdown
    activeSessions,     \* Set of currently live sessions
    closedSessions,     \* Monotonic set of killed/closed sessions (never resurrected)
    sessionRole,        \* [Sessions -> Roles]
    sessionParent,      \* [Sessions -> OptSession]
    dieWithParent,      \* [Sessions -> BOOLEAN]
    knowledgeMode,      \* [Sessions -> KnowledgeModes]
    sessionWorking,     \* [Sessions -> BOOLEAN] (stale Working resets on DaemonRestart)
    oneForAllEnabled,   \* Global One-for-All master switch
    sharedMemory,       \* Set of source sessions that have persisted shared memory entries
    daemonRunning,      \* Whether xqcd daemon is currently running

    \* Part 2: Center Panel Split-Pane Tree
    panes,              \* Non-empty subset of Panes currently open in the split tree
    focusedPane,        \* Currently focused pane (must belong to panes)
    paneSession,        \* [Panes -> OptSession] session bound to each pane
    settingsOpen,       \* Whether Settings view is open over the center panel
    savedPanes,         \* Snapshot of panes when Settings was opened
    savedFocused        \* Snapshot of focusedPane when Settings was opened

part1Vars == <<
    activeSessions, closedSessions, sessionRole, sessionParent,
    dieWithParent, knowledgeMode, sessionWorking, oneForAllEnabled,
    sharedMemory, daemonRunning
>>

part2Vars == <<
    panes, focusedPane, paneSession, settingsOpen, savedPanes, savedFocused
>>

vars == <<
    activeSessions, closedSessions, sessionRole, sessionParent,
    dieWithParent, knowledgeMode, sessionWorking, oneForAllEnabled,
    sharedMemory, daemonRunning,
    panes, focusedPane, paneSession, settingsOpen, savedPanes, savedFocused
>>

Symmetry == Permutations(Sessions) \cup Permutations(Panes)

-----------------------------------------------------------------------------
(* Helper Operators *)

\* Effective shared-knowledge visibility for session s:
\* TRUE iff global One-for-All is enabled AND the session is in OneForAll mode.
EffectiveSharedKnowledge(s) ==
    oneForAllEnabled /\ knowledgeMode[s] = "OneForAll"

\* Shared memory visible to session s (empty whenever isolated).
VisibleSharedMemory(s) ==
    IF EffectiveSharedKnowledge(s) THEN sharedMemory ELSE {}

\* Fixed-point transitive closure of dieWithParent descendants rooted at `killed`.
RECURSIVE CascadeStep(_, _)
CascadeStep(killed, steps) ==
    IF steps = 0 THEN killed
    ELSE
        LET next == killed \cup { c \in activeSessions :
                        dieWithParent[c] /\ sessionParent[c] \in killed }
        IN CascadeStep(next, steps - 1)

CascadeKilled(root) ==
    CascadeStep({root}, Cardinality(Sessions))

-----------------------------------------------------------------------------
(* Initial State *)

Init ==
    /\ activeSessions = {}
    /\ closedSessions = {}
    /\ sessionRole = [s \in Sessions |-> "Standard"]
    /\ sessionParent = [s \in Sessions |-> None]
    /\ dieWithParent = [s \in Sessions |-> FALSE]
    /\ knowledgeMode = [s \in Sessions |-> "OneForAll"]
    /\ sessionWorking = [s \in Sessions |-> FALSE]
    /\ oneForAllEnabled = TRUE
    /\ sharedMemory = {}
    /\ daemonRunning = TRUE
    /\ \E p \in Panes :
        /\ panes = {p}
        /\ focusedPane = p
        /\ savedPanes = {p}
        /\ savedFocused = p
    /\ paneSession = [p \in Panes |-> None]
    /\ settingsOpen = FALSE

-----------------------------------------------------------------------------
(* Part 1 Actions: Daemon, Swarm Hierarchy, One-for-All & Shutdown *)

\* Create a new top-level Standard or Orchestrator session with a fresh ID.
CreateSession(s, role, mode) ==
    /\ daemonRunning
    /\ s \in Sessions \ (activeSessions \cup closedSessions)
    /\ role \in {"Standard", "Orchestrator"}
    /\ mode \in KnowledgeModes
    /\ activeSessions' = activeSessions \cup {s}
    /\ sessionRole' = [sessionRole EXCEPT ![s] = role]
    /\ sessionParent' = [sessionParent EXCEPT ![s] = None]
    /\ dieWithParent' = [dieWithParent EXCEPT ![s] = FALSE]
    /\ knowledgeMode' = [knowledgeMode EXCEPT ![s] = mode]
    /\ sessionWorking' = [sessionWorking EXCEPT ![s] = FALSE]
    /\ UNCHANGED <<closedSessions, oneForAllEnabled, sharedMemory, daemonRunning>>
    /\ UNCHANGED part2Vars

\* Spawn an orchestrated worker under an active Orchestrator (or sub-orchestrating Worker).
SpawnOrchestratedWorker(parent, child, dwp, mode) ==
    /\ daemonRunning
    /\ parent \in activeSessions
    /\ sessionRole[parent] \in {"Orchestrator", "Worker"}
    /\ child \in Sessions \ (activeSessions \cup closedSessions)
    /\ dwp \in BOOLEAN
    /\ mode \in KnowledgeModes
    /\ activeSessions' = activeSessions \cup {child}
    /\ sessionRole' = [sessionRole EXCEPT ![child] = "Worker"]
    /\ sessionParent' = [sessionParent EXCEPT ![child] = parent]
    /\ dieWithParent' = [dieWithParent EXCEPT ![child] = dwp]
    /\ knowledgeMode' = [knowledgeMode EXCEPT ![child] = mode]
    /\ sessionWorking' = [sessionWorking EXCEPT ![child] = TRUE]
    /\ UNCHANGED <<closedSessions, oneForAllEnabled, sharedMemory, daemonRunning>>
    /\ UNCHANGED part2Vars

\* Toggle a live session between Idle and Working.
SetSessionWorking(s, working) ==
    /\ daemonRunning
    /\ s \in activeSessions
    /\ working \in BOOLEAN
    /\ sessionWorking[s] /= working
    /\ sessionWorking' = [sessionWorking EXCEPT ![s] = working]
    /\ UNCHANGED <<
        activeSessions, closedSessions, sessionRole, sessionParent,
        dieWithParent, knowledgeMode, oneForAllEnabled, sharedMemory, daemonRunning
       >>
    /\ UNCHANGED part2Vars

\* Kill a session and transitively cascade to all active dieWithParent children.
\* Detaches surviving non-dieWithParent children and clears dangling pane bindings.
KillSession(root) ==
    /\ daemonRunning
    /\ root \in activeSessions
    /\ LET killed == CascadeKilled(root)
       IN
        /\ activeSessions' = activeSessions \ killed
        /\ closedSessions' = closedSessions \cup killed
        /\ sessionWorking' = [s \in Sessions |->
               IF s \in killed THEN FALSE ELSE sessionWorking[s]]
        /\ sessionParent' = [s \in Sessions |->
               IF s \in killed \/ sessionParent[s] \in killed
               THEN None
               ELSE sessionParent[s]]
        /\ dieWithParent' = [s \in Sessions |->
               IF s \in killed THEN FALSE ELSE dieWithParent[s]]
        /\ paneSession' = [p \in Panes |->
               IF paneSession[p] \in killed THEN None ELSE paneSession[p]]
    /\ UNCHANGED <<sessionRole, knowledgeMode, oneForAllEnabled, sharedMemory, daemonRunning>>
    /\ UNCHANGED <<panes, focusedPane, settingsOpen, savedPanes, savedFocused>>

\* Daemon restart: reloads persisted non-closed sessions, resets stale working states
\* to idle, and never resurrects any closed session.
DaemonRestart ==
    /\ daemonRunning' = TRUE
    /\ activeSessions' = activeSessions \ closedSessions
    /\ sessionWorking' = [s \in Sessions |-> FALSE]
    /\ UNCHANGED <<
        closedSessions, sessionRole, sessionParent, dieWithParent,
        knowledgeMode, oneForAllEnabled, sharedMemory
       >>
    /\ UNCHANGED part2Vars

\* Flip global One-for-All master switch.
ToggleOneForAll ==
    /\ daemonRunning
    /\ oneForAllEnabled' = ~oneForAllEnabled
    /\ UNCHANGED <<
        activeSessions, closedSessions, sessionRole, sessionParent,
        dieWithParent, knowledgeMode, sessionWorking, sharedMemory, daemonRunning
       >>
    /\ UNCHANGED part2Vars

\* Switch a live session between OneForAll and Own knowledge mode.
SetSessionKnowledgeMode(s, mode) ==
    /\ daemonRunning
    /\ s \in activeSessions
    /\ mode \in KnowledgeModes
    /\ knowledgeMode[s] /= mode
    /\ knowledgeMode' = [knowledgeMode EXCEPT ![s] = mode]
    /\ UNCHANGED <<
        activeSessions, closedSessions, sessionRole, sessionParent,
        dieWithParent, sessionWorking, oneForAllEnabled, sharedMemory, daemonRunning
       >>
    /\ UNCHANGED part2Vars

\* Write an entry to One-for-All shared memory (only permitted when effective mode is OneForAll).
WriteSharedMemory(s) ==
    /\ daemonRunning
    /\ s \in activeSessions
    /\ EffectiveSharedKnowledge(s)
    /\ sharedMemory' = sharedMemory \cup {s}
    /\ UNCHANGED <<
        activeSessions, closedSessions, sessionRole, sessionParent,
        dieWithParent, knowledgeMode, sessionWorking, oneForAllEnabled, daemonRunning
       >>
    /\ UNCHANGED part2Vars

\* Clean shutdown: clears all active sessions, marks them closed, detaches pane bindings.
ShutdownClear ==
    /\ daemonRunning
    /\ daemonRunning' = FALSE
    /\ closedSessions' = closedSessions \cup activeSessions
    /\ activeSessions' = {}
    /\ sessionWorking' = [s \in Sessions |-> FALSE]
    /\ sessionParent' = [s \in Sessions |-> None]
    /\ dieWithParent' = [s \in Sessions |-> FALSE]
    /\ paneSession' = [p \in Panes |-> None]
    /\ UNCHANGED <<sessionRole, knowledgeMode, oneForAllEnabled, sharedMemory>>
    /\ UNCHANGED <<panes, focusedPane, settingsOpen, savedPanes, savedFocused>>

-----------------------------------------------------------------------------
(* Part 2 Actions: Center Panel Split-Pane Tree & Settings Overlay *)

\* Split the focused pane by adding an unused pane and moving focus to it.
SplitPane(newPane) ==
    /\ ~settingsOpen
    /\ newPane \in Panes \ panes
    /\ panes' = panes \cup {newPane}
    /\ focusedPane' = newPane
    /\ paneSession' = [paneSession EXCEPT ![newPane] = None]
    /\ UNCHANGED part1Vars
    /\ UNCHANGED <<settingsOpen, savedPanes, savedFocused>>

\* Close a pane when more than one pane is open, reassigning focus if needed.
ClosePane(p, nextFocus) ==
    /\ ~settingsOpen
    /\ p \in panes
    /\ Cardinality(panes) > 1
    /\ nextFocus \in panes \ {p}
    /\ panes' = panes \ {p}
    /\ focusedPane' = IF focusedPane = p THEN nextFocus ELSE focusedPane
    /\ paneSession' = [paneSession EXCEPT ![p] = None]
    /\ UNCHANGED part1Vars
    /\ UNCHANGED <<settingsOpen, savedPanes, savedFocused>>

\* Change focus to another open pane.
FocusPane(p) ==
    /\ ~settingsOpen
    /\ p \in panes
    /\ p /= focusedPane
    /\ focusedPane' = p
    /\ UNCHANGED part1Vars
    /\ UNCHANGED <<panes, paneSession, settingsOpen, savedPanes, savedFocused>>

\* Bind an open pane to a currently active session.
BindPaneSession(p, s) ==
    /\ ~settingsOpen
    /\ daemonRunning
    /\ p \in panes
    /\ s \in activeSessions
    /\ paneSession' = [paneSession EXCEPT ![p] = s]
    /\ UNCHANGED part1Vars
    /\ UNCHANGED <<panes, focusedPane, settingsOpen, savedPanes, savedFocused>>

\* Detach a session from an open pane (returning the pane to NewAgent view).
ClearPaneSession(p) ==
    /\ ~settingsOpen
    /\ p \in panes
    /\ paneSession[p] /= None
    /\ paneSession' = [paneSession EXCEPT ![p] = None]
    /\ UNCHANGED part1Vars
    /\ UNCHANGED <<panes, focusedPane, settingsOpen, savedPanes, savedFocused>>

\* Open Settings overlay, snapshotting exact pane set and focus.
OpenSettings ==
    /\ ~settingsOpen
    /\ settingsOpen' = TRUE
    /\ savedPanes' = panes
    /\ savedFocused' = focusedPane
    /\ UNCHANGED part1Vars
    /\ UNCHANGED <<panes, focusedPane, paneSession>>

\* Close Settings overlay, restoring exact saved pane set and focus.
CloseSettings ==
    /\ settingsOpen
    /\ settingsOpen' = FALSE
    /\ panes' = savedPanes
    /\ focusedPane' = savedFocused
    /\ UNCHANGED part1Vars
    /\ UNCHANGED <<paneSession, savedPanes, savedFocused>>

-----------------------------------------------------------------------------
(* Next-State Relation & Specification *)

Next ==
    \/ \E s \in Sessions, role \in {"Standard", "Orchestrator"}, mode \in KnowledgeModes :
           CreateSession(s, role, mode)
    \/ \E parent, child \in Sessions, dwp \in BOOLEAN, mode \in KnowledgeModes :
           SpawnOrchestratedWorker(parent, child, dwp, mode)
    \/ \E s \in Sessions, working \in BOOLEAN :
           SetSessionWorking(s, working)
    \/ \E root \in Sessions :
           KillSession(root)
    \/ DaemonRestart
    \/ ToggleOneForAll
    \/ \E s \in Sessions, mode \in KnowledgeModes :
           SetSessionKnowledgeMode(s, mode)
    \/ \E s \in Sessions :
           WriteSharedMemory(s)
    \/ ShutdownClear
    \/ \E newPane \in Panes :
           SplitPane(newPane)
    \/ \E p, nextFocus \in Panes :
           ClosePane(p, nextFocus)
    \/ \E p \in Panes :
           FocusPane(p)
    \/ \E p \in Panes, s \in Sessions :
           BindPaneSession(p, s)
    \/ \E p \in Panes :
           ClearPaneSession(p)
    \/ OpenSettings
    \/ CloseSettings

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* Safety Invariants *)

TypeOK ==
    /\ activeSessions \subseteq Sessions
    /\ closedSessions \subseteq Sessions
    /\ sessionRole \in [Sessions -> Roles]
    /\ sessionParent \in [Sessions -> OptSession]
    /\ dieWithParent \in [Sessions -> BOOLEAN]
    /\ knowledgeMode \in [Sessions -> KnowledgeModes]
    /\ sessionWorking \in [Sessions -> BOOLEAN]
    /\ oneForAllEnabled \in BOOLEAN
    /\ sharedMemory \subseteq Sessions
    /\ daemonRunning \in BOOLEAN
    /\ panes \subseteq Panes
    /\ panes /= {}
    /\ focusedPane \in Panes
    /\ paneSession \in [Panes -> OptSession]
    /\ settingsOpen \in BOOLEAN
    /\ savedPanes \subseteq Panes
    /\ savedPanes /= {}
    /\ savedFocused \in Panes

\* Part 1 Invariant 1: Closed/killed sessions can never reappear in activeSessions.
ClosedNeverResurrects ==
    activeSessions \cap closedSessions = {}

\* Part 1 Invariant 2: No active dieWithParent child has a missing or inactive parent.
NoOrphanDieWithParent ==
    \A s \in activeSessions :
        dieWithParent[s] => sessionParent[s] \in activeSessions

\* Part 1 Invariant 3: Effective shared-knowledge visibility is TRUE iff
\* oneForAllEnabled /\ knowledgeMode[s] = "OneForAll" (NEVER leaks to "Own").
OneForAllStrictIsolation ==
    \A s \in activeSessions :
        /\ (EffectiveSharedKnowledge(s) <=> (oneForAllEnabled /\ knowledgeMode[s] = "OneForAll"))
        /\ (knowledgeMode[s] = "Own" =>
                ~EffectiveSharedKnowledge(s) /\ VisibleSharedMemory(s) = {})
        /\ (~oneForAllEnabled =>
                ~EffectiveSharedKnowledge(s) /\ VisibleSharedMemory(s) = {})

\* Part 1 Invariant 4: When daemon is shut down, no active sessions remain.
CleanShutdown ==
    ~daemonRunning => activeSessions = {}

\* Part 2 Invariant 1: Focused pane always belongs to the active split-pane set.
FocusedPaneValid ==
    focusedPane \in panes

\* Part 2 Invariant 2: Every Some(s) bound in paneSession is currently active,
\* and closed panes carry no stale session binding.
NoDanglingPaneSession ==
    \A p \in Panes :
        paneSession[p] /= None => (p \in panes /\ paneSession[p] \in activeSessions)

\* Part 2 Invariant 3: While Settings is open, the saved layout matches the
\* exact split-pane set & focused pane so closing Settings restores them exactly.
SettingsPreservesLayout ==
    settingsOpen =>
        /\ savedPanes = panes
        /\ savedFocused = focusedPane
        /\ savedFocused \in savedPanes

\* Action safety property (checkable without SYMMETRY): closing Settings restores
\* exact saved pane set and focus.
SettingsCloseRestoresLayout ==
    [][(settingsOpen /\ ~settingsOpen') =>
        (panes' = savedPanes /\ focusedPane' = savedFocused)]_vars

=============================================================================
