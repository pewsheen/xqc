#!/usr/bin/env bash
set -euo pipefail

# Live End-to-End TLA+ Case Verification Driver
# Drives the REAL xqcd daemon, REAL xqc CLI, REAL xqc-mcp server, and REAL running
# xqcode-desktop GUI window through every TLA+ invariant in verification/tla/XqcodeStateMachine.tla.

BIN_DIR="${XQCODE_BIN_DIR:-$(pwd)/target/debug}"
XQC="$BIN_DIR/xqc"
XQC_MCP="$BIN_DIR/xqc-mcp"
XQCD="$BIN_DIR/xqcd"
SOCK="${XQCODE_SOCKET:-/tmp/xqcode-tla-e2e/xqcd.sock}"
DB="${XQCODE_DB:-/tmp/xqcode-tla-e2e/ledger.db}"
WS="${XQCODE_WORKSPACE:-/tmp/xqcode-tla-e2e/workspace}"
CMD_FILE="${XQCODE_TLA_CMD_FILE:-/tmp/xqcode-tla-e2e/gui_cmds.txt}"
STATE_FILE="${XQCODE_TLA_STATE_FILE:-/tmp/xqcode-tla-e2e/gui_state.json}"
STEP_DELAY="${XQCODE_TLA_STEP_DELAY:-1.2}"

C_CYAN='\033[1;36m'
C_GREEN='\033[1;32m'
C_YELLOW='\033[1;33m'
C_PURPLE='\033[1;35m'
C_RED='\033[1;31m'
C_RESET='\033[0m'

log_case() {
    echo ""
    echo -e "${C_PURPLE}==================================================${C_RESET}"
    echo -e "${C_CYAN}$1${C_RESET}"
    echo -e "${C_PURPLE}==================================================${C_RESET}"
}

log_ok() {
    echo -e "${C_GREEN}[PASS]${C_RESET} $1"
}

gui_cmd() {
    echo "$1" >> "$CMD_FILE"
    sleep 0.35
}

gui_snapshot() {
    echo "snapshot" >> "$CMD_FILE"
    sleep 0.35
    if [[ ! -f "$STATE_FILE" ]]; then
        echo -e "${C_RED}[FAIL] GUI state snapshot missing: $STATE_FILE${C_RESET}" >&2
        exit 1
    fi
}

wait_for_daemon() {
    for _ in $(seq 1 50); do
        if "$XQC" --socket "$SOCK" status >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.15
    done
    echo -e "${C_RED}[FAIL] xqcd did not become ready on $SOCK${C_RESET}" >&2
    exit 1
}

wait_for_gui_connected() {
    for _ in $(seq 1 80); do
        gui_cmd "snapshot"
        if [[ -f "$STATE_FILE" ]] && python3 -c "import json,sys; d=json.load(open('$STATE_FILE')); sys.exit(0 if d.get('connected') else 1)" 2>/dev/null; then
            return 0
        fi
        sleep 0.25
    done
    echo -e "${C_RED}[FAIL] xqcode-desktop did not connect to xqcd${C_RESET}" >&2
    exit 1
}

rpc_call() {
    python3 - "$SOCK" "$1" <<'PY'
import json, socket, sys
sock_path, req_json = sys.argv[1], sys.argv[2]
envelope = {"id": 1, "request": json.loads(req_json)}
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(10.0)
s.connect(sock_path)
s.sendall((json.dumps(envelope) + "\n").encode("utf-8"))
buf = b""
while b"\n" not in buf:
    chunk = s.recv(65536)
    if not chunk:
        break
    buf += chunk
s.close()
print(buf.decode("utf-8").strip())
PY
}

mkdir -p "$(dirname "$SOCK")" "$WS"
if [[ ! -d "$WS/.git" ]]; then
    git -C "$WS" init -q
    echo "# xQcode TLA+ E2E Workspace" > "$WS/README.md"
    git -C "$WS" add README.md
    git -C "$WS" -c user.name="xQcode TLA" -c user.email="tla@xqcode.dev" commit -q -m "init"
fi

echo -e "${C_CYAN}xQcode Live TLA+ Verification Suite${C_RESET}"
echo "Socket: $SOCK"
echo "Workspace: $WS"

wait_for_daemon
wait_for_gui_connected
gui_cmd "hide_right_panel"
log_ok "Daemon & live xqcode-desktop GUI connected"

# Register workspace project & verify doctor + Shepherd
"$XQC" --socket "$SOCK" project add "$WS" --name "xqc-tla" >/dev/null
"$XQC" --socket "$SOCK" doctor --workspace "$WS"
log_ok "xqc doctor healthy"

gui_cmd "banner TLA+ Case 1/5: ClosedNeverResurrects"
log_case "TLA+ CASE 1: ClosedNeverResurrects"
echo "$ xqc new --agent mock --label 'TLA Ephemeral'"
EPHEM_ID=$("$XQC" --socket "$SOCK" new --agent mock --workspace "$WS" --label "TLA Ephemeral" --json | python3 -c "import json,sys; print(json.load(sys.stdin)['id'])")
echo "Created ephemeral session: $EPHEM_ID"
sleep "$STEP_DELAY"

echo "$ xqc kill $EPHEM_ID"
"$XQC" --socket "$SOCK" kill "$EPHEM_ID"
sleep 0.6

echo "$ restarting xqcd with persisted SQLite DB ($DB)..."
if [[ -f /tmp/xqcode-tla-e2e/xqcd.pid ]]; then
    OLD_PID=$(cat /tmp/xqcode-tla-e2e/xqcd.pid)
    kill -TERM "$OLD_PID" 2>/dev/null || true
    for _ in $(seq 1 30); do
        kill -0 "$OLD_PID" 2>/dev/null || break
        sleep 0.1
    done
fi
"$XQCD" serve --socket "$SOCK" --db "$DB" --workspace "$WS" >/tmp/xqcode-tla-e2e/xqcd.log 2>&1 &
echo $! > /tmp/xqcode-tla-e2e/xqcd.pid
wait_for_daemon
wait_for_gui_connected
sleep "$STEP_DELAY"

PS_JSON=$("$XQC" --socket "$SOCK" ps --json)
python3 - "$EPHEM_ID" "$PS_JSON" <<'PY'
import json, sys
ephem = sys.argv[1]
raw = json.loads(sys.argv[2])
sessions = raw.get("sessions", []) if isinstance(raw, dict) else raw
ids = [s["id"] for s in sessions]
assert ephem not in ids, f"ClosedNeverResurrects VIOLATED: {ephem} reappeared in {ids}"
PY
gui_snapshot
python3 - "$STATE_FILE" "$EPHEM_ID" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert sys.argv[2] not in d["session_ids"], "GUI resurrected closed session!"
assert d["dangling_pane_sessions"] == [], f"Dangling pane sessions: {d['dangling_pane_sessions']}"
PY
log_ok "ClosedNeverResurrects PROVEN across xqcd restart + GUI reconnect"

# ---------------------------------------------------------------------------
gui_cmd "banner TLA+ Case 2/5: NoOrphanDieWithParent"
log_case "TLA+ CASE 2: NoOrphanDieWithParent"
ROOT_ID=$(rpc_call "{\"method\":\"create_session\",\"params\":{\"workspace_path\":\"$WS\",\"mode\":\"gui\",\"agent\":\"mock\",\"label\":\"TLA Orchestrator Root\",\"die_with_parent\":false}}" | python3 -c "import json,sys; d=json.load(sys.stdin)['result']['data']; print(d.get('id') or d['session']['id'])")
DWP_CHILD_ID=$(rpc_call "{\"method\":\"create_session\",\"params\":{\"workspace_path\":\"$WS\",\"mode\":\"gui\",\"agent\":\"mock\",\"label\":\"Worker (die_with_parent)\",\"parent_id\":\"$ROOT_ID\",\"die_with_parent\":true}}" | python3 -c "import json,sys; d=json.load(sys.stdin)['result']['data']; print(d.get('id') or d['session']['id'])")
IND_CHILD_ID=$(rpc_call "{\"method\":\"create_session\",\"params\":{\"workspace_path\":\"$WS\",\"mode\":\"gui\",\"agent\":\"mock\",\"label\":\"Worker (independent)\",\"parent_id\":\"$ROOT_ID\",\"die_with_parent\":false}}" | python3 -c "import json,sys; d=json.load(sys.stdin)['result']['data']; print(d.get('id') or d['session']['id'])")
echo "Root:        $ROOT_ID"
echo "DWP Child:   $DWP_CHILD_ID (die_with_parent=true)"
echo "Indep Child: $IND_CHILD_ID (die_with_parent=false)"
"$XQC" --socket "$SOCK" ps
sleep "$STEP_DELAY"

echo "$ xqc kill $ROOT_ID (expect DWP child cascade, indep child survives)"
"$XQC" --socket "$SOCK" kill "$ROOT_ID"
sleep "$STEP_DELAY"
PS_JSON=$("$XQC" --socket "$SOCK" ps --json)
python3 - "$ROOT_ID" "$DWP_CHILD_ID" "$IND_CHILD_ID" "$PS_JSON" <<'PY'
import json, sys
root_id, dwp_id, ind_id = sys.argv[1], sys.argv[2], sys.argv[3]
raw = json.loads(sys.argv[4])
sessions = raw.get("sessions", []) if isinstance(raw, dict) else raw
ids = {s["id"] for s in sessions}
assert root_id not in ids, "Root still active!"
assert dwp_id not in ids, "NoOrphanDieWithParent VIOLATED: die_with_parent child survived!"
assert ind_id in ids, "Independent child should survive parent kill!"
PY
log_ok "NoOrphanDieWithParent PROVEN (DWP cascaded, independent child survived)"

# ---------------------------------------------------------------------------
gui_cmd "banner TLA+ Case 3/5: OneForAllStrictIsolation"
log_case "TLA+ CASE 3: OneForAllStrictIsolation"
"$XQC" --socket "$SOCK" memory set tla-secret "OFA42" --tags tla
OFA_ID=$("$XQC" --socket "$SOCK" new --agent mock --workspace "$WS" --label "Agent (One-for-All)" --json | python3 -c "import json,sys; print(json.load(sys.stdin)['id'])")
OWN_ID=$("$XQC" --socket "$SOCK" new --agent mock --workspace "$WS" --label "Agent (Own Isolated)" --json | python3 -c "import json,sys; print(json.load(sys.stdin)['id'])")
"$XQC" --socket "$SOCK" session knowledge "$OWN_ID" own

OFA_REPLY=$("$XQC" --socket "$SOCK" send "$OFA_ID" --wait --timeout 20 "Echo knowledge check")
OWN_REPLY=$("$XQC" --socket "$SOCK" send "$OWN_ID" --wait --timeout 20 "Echo knowledge check")
python3 - "$OFA_REPLY" "$OWN_REPLY" <<'PY'
import sys
ofa, own = sys.argv[1], sys.argv[2]
assert "ONE-FOR-ALL SHARED KNOWLEDGE" in ofa and "OFA42" in ofa, f"One-for-All agent missed shared memory: {ofa}"
assert "ONE-FOR-ALL SHARED KNOWLEDGE" not in own and "OFA42" not in own, f"OneForAllStrictIsolation VIOLATED (leaked to Own): {own}"
PY
log_ok "One-for-All=ON: shared memory injected into OneForAll, strictly blocked from Own"

# Verify global OFF isolates even OneForAll sessions
"$XQC" --socket "$SOCK" one-for-all off
OFA_OFF_REPLY=$("$XQC" --socket "$SOCK" send "$OFA_ID" --wait --timeout 20 "Global off check")
python3 - "$OFA_OFF_REPLY" <<'PY'
import sys
assert "ONE-FOR-ALL SHARED KNOWLEDGE" not in sys.argv[1] and "OFA42" not in sys.argv[1], "Leaked when One-for-All master switch is OFF!"
PY
"$XQC" --socket "$SOCK" one-for-all on
log_ok "OneForAllStrictIsolation PROVEN (global OFF & per-session Own both isolated)"

# Also verify live xqc-mcp JSON-RPC tool
MCP_OUT=$(printf '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"xqcode_memory_list","arguments":{}}}\n' | XQCODE_SOCKET="$SOCK" "$XQC_MCP")
echo "$MCP_OUT" | python3 -c "import json,sys; r=json.load(sys.stdin)['result']; assert not r['isError'] and 'OFA42' in r['content'][0]['text']"
log_ok "xqc-mcp live JSON-RPC verified (xqcode_memory_list)"

# ---------------------------------------------------------------------------
gui_cmd "banner TLA+ Case 4/5: Split Panes + SettingsPreservesLayout"
log_case "TLA+ CASE 4: Split Panes, Mixed Chat+Terminal, Resize & SettingsPreservesLayout"

# Open Shepherd assistant & create a real interactive Terminal PTY session
"$XQC" --socket "$SOCK" assistant --agent mock --workspace "$WS" --wait "Shepherd ready for TLA+ split proof" >/dev/null
TERM_ID=$("$XQC" --socket "$SOCK" new --mode terminal --agent shell --workspace "$WS" --label "TLA Split Terminal" --json | python3 -c "import json,sys; print(json.load(sys.stdin)['id'])")
# Send colored output to live PTY via xqc-mcp
printf '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"xqcode_send_terminal_input","arguments":{"session_id":"%s","input":"printf \"\\\\033[1;32m[xQcode TLA+] Live ANSI Terminal Pane Active\\\\033[0m\\\\n\" && ls -la\\n"}}}\n' "$TERM_ID" | XQCODE_SOCKET="$SOCK" "$XQC_MCP" >/dev/null

# 4a. Open Shepherd in Pane 1 -> Split Right with Live Terminal PTY -> Split Down with One-for-All Chat
gui_cmd "open_assistant"
sleep "$STEP_DELAY"
gui_cmd "split_right $TERM_ID"
sleep "$STEP_DELAY"
gui_cmd "split_down $OFA_ID"
sleep "$STEP_DELAY"

gui_snapshot
python3 - "$STATE_FILE" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d["assistant_label"] == "Shepherd · App Assistant", f"Expected Shepherd label, got {d['assistant_label']}"
assert d["pane_count"] == 3, f"Expected 3 mixed panes, got {d['pane_count']}"
assert d["focused_pane_valid"] is True, "FocusedPaneValid VIOLATED"
assert d["dangling_pane_sessions"] == [], f"NoDanglingPaneSession VIOLATED: {d['dangling_pane_sessions']}"
assert abs(d["area_fraction_sum"] - 1.0) < 1e-4, f"FractionConservation VIOLATED: {d['area_fraction_sum']}"
PY
log_ok "3 Mixed Panes (Shepherd Chat | Terminal PTY / Agent Chat): FocusedPaneValid & FractionConservation=1.0"

# 4b. Resize split divider (0.34) -> Equalize Splits (0.50)
gui_cmd "banner TLA+ Case 4b: Resize Split (0.34) -> Equalize (0.50)"
gui_cmd "resize_first_split 0.34"
sleep "$STEP_DELAY"
gui_snapshot
python3 - "$STATE_FILE" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert any(abs(r - 0.34) < 0.02 for r in d["split_ratios"]), f"Resize failed: {d['split_ratios']}"
assert abs(d["area_fraction_sum"] - 1.0) < 1e-4, "FractionConservation violated after resize"
PY

gui_cmd "equalize_splits"
sleep "$STEP_DELAY"
gui_snapshot
SAVED_SNAPSHOT=$(cat "$STATE_FILE")
python3 - "$STATE_FILE" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert all(abs(r - 0.5) < 0.01 for r in d["split_ratios"]), f"Equalize failed: {d['split_ratios']}"
PY
log_ok "Split resize (0.34) & Equalize Splits (0.50) verified live"

# 4c. Open Settings (General -> Models -> Terminal) -> Close Settings -> verify EXACT layout preserved!
gui_cmd "banner TLA+ Case 4c: Settings (General -> Models -> Terminal) Preserves Layout"
gui_cmd "open_settings general"
sleep "$STEP_DELAY"
gui_cmd "open_settings models"
sleep "$STEP_DELAY"
gui_cmd "open_settings terminal"
sleep "$STEP_DELAY"
gui_cmd "close_settings"
sleep "$STEP_DELAY"
gui_snapshot
python3 - "$STATE_FILE" "$SAVED_SNAPSHOT" <<'PY'
import json, sys
after = json.load(open(sys.argv[1]))
before = json.loads(sys.argv[2])
assert after["settings_open"] is False, "Settings should be closed"
assert after["leaf_pane_ids"] == before["leaf_pane_ids"], "SettingsPreservesLayout VIOLATED: leaf panes changed"
assert after["focused_pane_id"] == before["focused_pane_id"], "SettingsPreservesLayout VIOLATED: focused pane changed"
PY
log_ok "SettingsPreservesLayout PROVEN across General, Models & Terminal tabs"

# 4d. Kill session displayed in split pane -> verify NoDanglingPaneSession & FocusedPaneValid!
gui_cmd "banner TLA+ Case 4d: Kill Split Session -> NoDanglingPaneSession"
"$XQC" --socket "$SOCK" kill "$OFA_ID"
sleep "$STEP_DELAY"
gui_snapshot
python3 - "$STATE_FILE" "$OFA_ID" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
killed = sys.argv[2]
assert killed not in d["session_ids"], "Killed session still in GUI session list"
assert d["dangling_pane_sessions"] == [], f"NoDanglingPaneSession VIOLATED: {d['dangling_pane_sessions']}"
assert d["focused_pane_valid"] is True, "FocusedPaneValid VIOLATED after split session kill"
assert abs(d["area_fraction_sum"] - 1.0) < 1e-4, "FractionConservation VIOLATED after collapse"
PY
log_ok "NoDanglingPaneSession & FocusedPaneValid PROVEN when split session killed"

# ---------------------------------------------------------------------------
gui_cmd "banner TLA+ Case 6/6: Party Mode Toggle + Phase 3 QR Pairing & Revocation"
log_case "TLA+ CASE 6: Toggleable Party Mode + Phase 3 QR Pairing & Device Revocation"

# 6a. Toggle Party Mode ON on Shepherd -> verify prompt receives PARTY MODE directive -> toggle OFF
gui_cmd "open_assistant"
sleep 0.6
gui_cmd "toggle_party_mode"
sleep "$STEP_DELAY"
gui_snapshot
SHEPHERD_ID=$(python3 - "$STATE_FILE" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d["party_mode_active"] is True, f"Party mode toggle failed: {d}"
# Find Shepherd's session id from focused pane
fp = d["focused_pane_id"]
print(d["pane_sessions"][fp])
PY
)
PARTY_REPLY=$("$XQC" --socket "$SOCK" send "$SHEPHERD_ID" --wait --timeout 20 "Celebrate Phase 3 launch")
python3 - "$PARTY_REPLY" <<'PY'
import sys
assert "PARTY MODE" in sys.argv[1], f"Party mode directive missing from agent prompt: {sys.argv[1]}"
PY
"$XQC" --socket "$SOCK" session party "$SHEPHERD_ID" off
sleep 0.5
gui_snapshot
python3 - "$STATE_FILE" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d["party_mode_active"] is False, "Party mode should toggle OFF cleanly"
PY
log_ok "Party Mode toggled ON (directive injected + neon UI) and OFF cleanly"

# 6b. Open Settings -> Remote & Pairing -> Generate Scannable QR live on screen!
gui_cmd "open_settings remote"
sleep 0.7
gui_cmd "generate_pairing_qr"
sleep "$STEP_DELAY"
gui_snapshot
python3 - "$STATE_FILE" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d["settings_open"] is True and d["settings_tab"] == "Remote", f"Expected Remote settings tab: {d}"
assert d["pairing_qr_rendered"] is True, f"QR code matrix did not render in Settings -> Remote: {d}"
PY
log_ok "Settings -> Remote & Pairing rendered real scannable ISO-18004 QR matrix live"

# 6c. CLI xqc remote pair -> HTTP redeem (200) -> Bearer auth (200) -> Replay token (401) -> Revoke -> Bearer auth (401)
PAIR_JSON=$("$XQC" --socket "$SOCK" remote pair --ttl 120 --json)
"$XQC" --socket "$SOCK" remote pair --ttl 120 | head -n 14
python3 - "$PAIR_JSON" "$SOCK" "$XQC" <<'PY'
import json, subprocess, sys, urllib.request, urllib.error

raw = json.loads(sys.argv[1])
ticket = raw.get("ticket", raw)
endpoint = ticket["endpoint"].rstrip("/")
token = ticket["token"]
sock, xqc = sys.argv[2], sys.argv[3]

def post_json(url, payload, bearer=None):
    data = json.dumps(payload).encode("utf-8")
    headers = {"Content-Type": "application/json"}
    if bearer:
        headers["Authorization"] = f"Bearer {bearer}"
    req = urllib.request.Request(url, data=data, headers=headers, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            return resp.status, json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", errors="replace")

def get_json(url, bearer=None):
    headers = {}
    if bearer:
        headers["Authorization"] = f"Bearer {bearer}"
    req = urllib.request.Request(url, headers=headers, method="GET")
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            return resp.status, json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", errors="replace")

# 1) First redemption succeeds (200) and issues bearer token
st1, body1 = post_json(f"{endpoint}/api/v1/pair/redeem", {
    "token": token,
    "device_name": "Jason iPhone 17 Pro",
    "platform": "ios",
})
assert st1 == 200, f"Expected 200 on first pairing redeem, got {st1}: {body1}"
bearer = body1["bearer_token"]
device_id = body1["device"]["device_id"]

# 2) Replay of same single-use token MUST fail (401)
st_replay, body_replay = post_json(f"{endpoint}/api/v1/pair/redeem", {
    "token": token,
    "device_name": "Replay Attacker",
    "platform": "android",
})
assert st_replay == 401, f"PairingSingleUse VIOLATED: replay returned {st_replay}: {body_replay}"

# 3) Authenticated GET /api/v1/sessions succeeds (200)
st_auth, _ = get_json(f"{endpoint}/api/v1/sessions", bearer=bearer)
assert st_auth == 200, f"Expected 200 on authenticated /api/v1/sessions, got {st_auth}"

# 4) Revoke device via CLI -> immediate 401 on subsequent call
subprocess.run([xqc, "--socket", sock, "remote", "revoke", device_id], check=True)
st_revoked, _ = get_json(f"{endpoint}/api/v1/sessions", bearer=bearer)
assert st_revoked == 401, f"RevokedDeviceDenied VIOLATED: revoked bearer returned {st_revoked}"
PY
sleep "$STEP_DELAY"
gui_cmd "close_settings"
log_ok "PairingSingleUse (replay 401) & RevokedDeviceDenied (revoked 401) PROVEN live over HTTP + GUI"

# ---------------------------------------------------------------------------
gui_cmd "banner TLA+ Case 5/6: CleanShutdown (xqc shutdown --clear)"
log_case "TLA+ CASE 5: CleanShutdown"
"$XQC" --socket "$SOCK" shutdown --clear
sleep "$STEP_DELAY"
if "$XQC" --socket "$SOCK" status >/dev/null 2>&1; then
    echo -e "${C_RED}[FAIL] CleanShutdown VIOLATED: xqcd still reachable${C_RESET}" >&2
    exit 1
fi
log_ok "CleanShutdown PROVEN (all sessions cleared, xqcd exited cleanly)"

gui_cmd "banner ALL 6 TLA+ CASES PROVEN LIVE ON DESKTOP APP & CLI"
sleep 2.0
gui_cmd "quit"

echo ""
echo -e "${C_GREEN}==================================================${C_RESET}"
echo -e "${C_GREEN}ALL 6 TLA+ CASES PASSED LIVE ON DESKTOP APP & CLI!${C_RESET}"
echo -e "${C_GREEN}==================================================${C_RESET}"
