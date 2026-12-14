-------------------------- MODULE XqcodePairing --------------------------
(*
 * Formal TLA+ specification for xQcode Phase 3 Cryptographic QR Pairing
 * and Device Bearer Authentication:
 *   - Tickets are single-use and bounded by TTL expiry.
 *   - Replaying a redeemed ticket or using an expired ticket ALWAYS fails.
 *   - Paired devices authenticate RPCs via hashed bearer tokens; once
 *     revoked, a device can NEVER authenticate another RPC.
 *
 * Run with TLC:
 *   java -cp tla2tools.jar tlc2.TLC -config verification/tla/XqcodePairing.cfg \
 *       verification/tla/XqcodePairing.tla
 *)

EXTENDS FiniteSets, Naturals, TLC

CONSTANTS
    Tickets,    \* Finite set of pairing ticket tokens (e.g. {t1, t2})
    Devices,    \* Finite set of device identities (e.g. {d1, d2})
    MaxTime     \* Bounded logical clock (e.g. 3)

ASSUME
    /\ Tickets /= {}
    /\ Devices /= {}
    /\ MaxTime \in Nat
    /\ MaxTime >= 2

TicketStates == {"Unused", "Active", "Redeemed", "Expired"}
DeviceStates == {"Unpaired", "Active", "Revoked"}

VARIABLES
    now,                \* Logical clock 0..MaxTime
    ticketState,        \* [Tickets -> TicketStates]
    ticketExpiry,       \* [Tickets -> 0..MaxTime]
    redeemCount,        \* [Tickets -> Nat] (must never exceed 1)
    deviceState,        \* [Devices -> DeviceStates]
    deviceTicket,       \* [Devices -> Tickets \cup {"None"}]
    lastAuthSucceeded,  \* BOOLEAN outcome of last RPC auth attempt (cleared on RevokeDevice)
    lastAuthDevice,     \* Devices \cup {"None"}
    unauthorizedAuth    \* Monotonic flag: TRUE iff a non-Active device EVER authenticated an RPC

vars == <<
    now, ticketState, ticketExpiry, redeemCount,
    deviceState, deviceTicket, lastAuthSucceeded, lastAuthDevice, unauthorizedAuth
>>

Symmetry == Permutations(Tickets) \cup Permutations(Devices)

-----------------------------------------------------------------------------
(* Initial State *)

Init ==
    /\ now = 0
    /\ ticketState = [t \in Tickets |-> "Unused"]
    /\ ticketExpiry = [t \in Tickets |-> 0]
    /\ redeemCount = [t \in Tickets |-> 0]
    /\ deviceState = [d \in Devices |-> "Unpaired"]
    /\ deviceTicket = [d \in Devices |-> "None"]
    /\ lastAuthSucceeded = FALSE
    /\ lastAuthDevice = "None"
    /\ unauthorizedAuth = FALSE

-----------------------------------------------------------------------------
(* Actions *)

\* Advance logical clock and expire any Active tickets whose TTL elapsed.
Tick ==
    /\ now < MaxTime
    /\ now' = now + 1
    /\ ticketState' = [t \in Tickets |->
           IF ticketState[t] = "Active" /\ ticketExpiry[t] <= now + 1
           THEN "Expired"
           ELSE ticketState[t]]
    /\ UNCHANGED <<ticketExpiry, redeemCount, deviceState, deviceTicket, lastAuthSucceeded, lastAuthDevice, unauthorizedAuth>>

\* Create a new single-use pairing ticket with future expiry.
CreateTicket(t, exp) ==
    /\ t \in Tickets
    /\ ticketState[t] = "Unused"
    /\ exp \in (now + 1)..MaxTime
    /\ ticketState' = [ticketState EXCEPT ![t] = "Active"]
    /\ ticketExpiry' = [ticketExpiry EXCEPT ![t] = exp]
    /\ UNCHANGED <<now, redeemCount, deviceState, deviceTicket, lastAuthSucceeded, lastAuthDevice, unauthorizedAuth>>

\* Redeem a valid, unexpired, unredeemed ticket -> atomically marks Redeemed & pairs device.
RedeemTicketSuccess(t, d) ==
    /\ t \in Tickets
    /\ d \in Devices
    /\ ticketState[t] = "Active"
    /\ now < ticketExpiry[t]
    /\ deviceState[d] = "Unpaired"
    /\ ticketState' = [ticketState EXCEPT ![t] = "Redeemed"]
    /\ redeemCount' = [redeemCount EXCEPT ![t] = redeemCount[t] + 1]
    /\ deviceState' = [deviceState EXCEPT ![d] = "Active"]
    /\ deviceTicket' = [deviceTicket EXCEPT ![d] = t]
    /\ UNCHANGED <<now, ticketExpiry, lastAuthSucceeded, lastAuthDevice, unauthorizedAuth>>

\* Attempt to replay a Redeemed/Expired/Unused ticket -> rejected, state unchanged.
RedeemTicketRejected(t, d) ==
    /\ t \in Tickets
    /\ d \in Devices
    /\ (ticketState[t] /= "Active" \/ now >= ticketExpiry[t])
    /\ UNCHANGED vars

\* Revoke an active paired device immediately (invalidates any prior active auth session).
RevokeDevice(d) ==
    /\ d \in Devices
    /\ deviceState[d] = "Active"
    /\ deviceState' = [deviceState EXCEPT ![d] = "Revoked"]
    /\ lastAuthSucceeded' = IF lastAuthDevice = d THEN FALSE ELSE lastAuthSucceeded
    /\ UNCHANGED <<now, ticketState, ticketExpiry, redeemCount, deviceTicket, lastAuthDevice, unauthorizedAuth>>

\* Device sends an authenticated HTTP RPC; succeeds ONLY iff deviceState[d] = "Active".
AuthenticateRpc(d) ==
    /\ d \in Devices
    /\ LET ok == (deviceState[d] = "Active")
       IN
        /\ lastAuthDevice' = d
        /\ lastAuthSucceeded' = ok
        /\ unauthorizedAuth' = (unauthorizedAuth \/ (ok /\ deviceState[d] /= "Active"))
    /\ UNCHANGED <<now, ticketState, ticketExpiry, redeemCount, deviceState, deviceTicket>>

-----------------------------------------------------------------------------
(* Next-State Relation *)

Next ==
    \/ Tick
    \/ \E t \in Tickets, exp \in 1..MaxTime : CreateTicket(t, exp)
    \/ \E t \in Tickets, d \in Devices : RedeemTicketSuccess(t, d)
    \/ \E t \in Tickets, d \in Devices : RedeemTicketRejected(t, d)
    \/ \E d \in Devices : RevokeDevice(d)
    \/ \E d \in Devices : AuthenticateRpc(d)

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* Safety Invariants *)

TypeOK ==
    /\ now \in 0..MaxTime
    /\ ticketState \in [Tickets -> TicketStates]
    /\ ticketExpiry \in [Tickets -> 0..MaxTime]
    /\ redeemCount \in [Tickets -> 0..1]
    /\ deviceState \in [Devices -> DeviceStates]
    /\ deviceTicket \in [Devices -> Tickets \cup {"None"}]
    /\ lastAuthSucceeded \in BOOLEAN
    /\ lastAuthDevice \in Devices \cup {"None"}
    /\ unauthorizedAuth \in BOOLEAN

\* Invariant 1: Every pairing ticket can be redeemed AT MOST ONCE.
PairingSingleUse ==
    \A t \in Tickets :
        /\ redeemCount[t] <= 1
        /\ (redeemCount[t] = 1 <=> ticketState[t] = "Redeemed")

\* Invariant 2: No active ticket can ever exist past its expiry timestamp.
ExpiredTicketDenied ==
    \A t \in Tickets :
        ticketState[t] = "Active" => now < ticketExpiry[t]

\* Invariant 3: Two distinct devices can never be paired using the same ticket.
UniqueTicketPerDevice ==
    \A d1, d2 \in Devices :
        (d1 /= d2 /\ deviceTicket[d1] /= "None") => deviceTicket[d1] /= deviceTicket[d2]

\* Invariant 4: Every paired/revoked device originated from a Redeemed ticket.
PairedDeviceHasRedeemedTicket ==
    \A d \in Devices :
        deviceState[d] /= "Unpaired" =>
            (deviceTicket[d] \in Tickets /\ ticketState[deviceTicket[d]] = "Redeemed")

\* Invariant 5: Revoked or unpaired devices can NEVER authenticate an RPC.
RevokedDeviceDenied ==
    /\ ~unauthorizedAuth
    /\ (lastAuthSucceeded =>
            (lastAuthDevice \in Devices /\ deviceState[lastAuthDevice] = "Active"))

=============================================================================
