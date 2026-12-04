------------------------------ MODULE PoolLease ------------------------------
(*
 * Formal TLA+ specification of multi-machine `vapord` lease coordination
 * with monotonic fencing tokens (`LeaseToken`), TTL expiry, and active
 * session counters (`active_sessions`, `active_frontier_sessions`).
 *
 * Matches `Lease`, `LeaseToken`, `AccountRecord`, `AccountReadiness`, and
 * `ModelTier` in `crates/vapor-proto/src/lib.rs`.
 *)

EXTENDS Integers, FiniteSets

CONSTANTS
    Sessions,       \* Finite set of SessionIds (e.g., {"s1", "s2"})
    Hosts,          \* Finite set of HostIds participating in the mesh (e.g., {"h1", "h2"})
    Accounts,       \* Finite set of enrolled AccountIds (e.g., {"a1", "a2"})
    Tiers,          \* ModelTier values (e.g., {"frontier", "standard"})
    MaxTime,        \* Logical clock upper bound for finite TLC model checking
    LeaseTTL,       \* Lease time-to-live in clock ticks (>= 1)
    MaxToken        \* Upper bound on LeaseToken for finite TLC model checking

ReadinessStates == {"ready", "limited", "held", "signed_out"}

VARIABLES
    now,                        \* Logical clock (0..MaxTime)
    next_token,                 \* Next monotonic LeaseToken to issue
    last_issued_token,          \* Most recently issued LeaseToken (0 before first issue)
    session_max_token,          \* [Sessions -> 0..MaxToken] highest token issued per session
    leases,                     \* Set of active lease records
    active_sessions,            \* [Accounts -> Int] active lease counter per account
    active_frontier_sessions,   \* [Accounts -> Int] active frontier lease counter per account
    readiness                   \* [Accounts -> ReadinessStates]

vars == <<
    now,
    next_token,
    last_issued_token,
    session_max_token,
    leases,
    active_sessions,
    active_frontier_sessions,
    readiness
>>

-----------------------------------------------------------------------------
(* Helper predicates *)

IsLeaseRecord(l) ==
    /\ l.token \in 1..MaxToken
    /\ l.session \in Sessions
    /\ l.host \in Hosts
    /\ l.account \in Accounts
    /\ l.tier \in Tiers
    /\ l.acquired_at \in 0..MaxTime
    /\ l.expires_at \in 0..(MaxTime + LeaseTTL)
    /\ l.acquired_at <= l.expires_at

-----------------------------------------------------------------------------
(* Initial State *)

Init ==
    /\ now = 0
    /\ next_token = 1
    /\ last_issued_token = 0
    /\ session_max_token = [s \in Sessions |-> 0]
    /\ leases = {}
    /\ active_sessions = [a \in Accounts |-> 0]
    /\ active_frontier_sessions = [a \in Accounts |-> 0]
    /\ readiness = [a \in Accounts |-> "ready"]

-----------------------------------------------------------------------------
(* Actions *)

\* Acquire a new lease for session `s` on host `h` against ready account `a`.
\* Issues a strictly increasing fencing token and increments active counters.
AcquireLease(s, h, a, tier) ==
    /\ next_token <= MaxToken
    /\ readiness[a] = "ready"
    /\ ~\E l \in leases : l.session = s
    /\ LET tok == next_token
           new_lease == [
               token       |-> tok,
               session     |-> s,
               host        |-> h,
               account     |-> a,
               tier        |-> tier,
               acquired_at |-> now,
               expires_at  |-> now + LeaseTTL
           ]
       IN
        /\ next_token' = next_token + 1
        /\ last_issued_token' = tok
        /\ session_max_token' = [session_max_token EXCEPT ![s] = tok]
        /\ leases' = leases \cup {new_lease}
        /\ active_sessions' = [active_sessions EXCEPT ![a] = @ + 1]
        /\ active_frontier_sessions' =
            IF tier = "frontier"
            THEN [active_frontier_sessions EXCEPT ![a] = @ + 1]
            ELSE active_frontier_sessions
        /\ UNCHANGED <<now, readiness>>

\* Renew an active, unexpired lease identified by its fencing token.
RenewLease(tok) ==
    \E l \in leases :
        /\ l.token = tok
        /\ l.expires_at > now
        /\ LET renewed == [l EXCEPT !.expires_at = now + LeaseTTL]
           IN leases' = (leases \ {l}) \cup {renewed}
        /\ UNCHANGED <<
            now, next_token, last_issued_token, session_max_token,
            active_sessions, active_frontier_sessions, readiness
           >>

\* Explicitly release an active lease by its fencing token.
ReleaseLease(tok) ==
    \E l \in leases :
        /\ l.token = tok
        /\ leases' = leases \ {l}
        /\ active_sessions' = [active_sessions EXCEPT ![l.account] = @ - 1]
        /\ active_frontier_sessions' =
            IF l.tier = "frontier"
            THEN [active_frontier_sessions EXCEPT ![l.account] = @ - 1]
            ELSE active_frontier_sessions
        /\ UNCHANGED <<now, next_token, last_issued_token, session_max_token, readiness>>

\* Reject a stale fencing token (already released or expired) with no state mutation.
RejectStaleToken(tok) ==
    /\ tok \in 1..MaxToken
    /\ tok < next_token
    /\ ~\E l \in leases : l.token = tok
    /\ UNCHANGED vars

\* Advance logical clock by 1 tick and reap all leases whose TTL has expired.
TickAndExpire ==
    /\ now < MaxTime
    /\ LET next_now == now + 1
           expired == {l \in leases : l.expires_at <= next_now}
       IN
        /\ now' = next_now
        /\ leases' = leases \ expired
        /\ active_sessions' =
            [a \in Accounts |->
                active_sessions[a] - Cardinality({l \in expired : l.account = a})]
        /\ active_frontier_sessions' =
            [a \in Accounts |->
                active_frontier_sessions[a] -
                    Cardinality({l \in expired : l.account = a /\ l.tier = "frontier"})]
        /\ UNCHANGED <<next_token, last_issued_token, session_max_token, readiness>>

\* Account readiness changes (e.g., rate limit detected, held, signed out, or recovered).
SetAccountReadiness(a, r) ==
    /\ readiness[a] # r
    /\ readiness' = [readiness EXCEPT ![a] = r]
    /\ UNCHANGED <<
        now, next_token, last_issued_token, session_max_token,
        leases, active_sessions, active_frontier_sessions
       >>

-----------------------------------------------------------------------------
(* Next-state relation and Specification *)

Next ==
    \/ \E s \in Sessions, h \in Hosts, a \in Accounts, tier \in Tiers :
        AcquireLease(s, h, a, tier)
    \/ \E tok \in 1..MaxToken : RenewLease(tok)
    \/ \E tok \in 1..MaxToken : ReleaseLease(tok)
    \/ \E tok \in 1..MaxToken : RejectStaleToken(tok)
    \/ TickAndExpire
    \/ \E a \in Accounts, r \in ReadinessStates : SetAccountReadiness(a, r)

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* Safety Invariants *)

TypeOK ==
    /\ now \in 0..MaxTime
    /\ next_token \in 1..(MaxToken + 1)
    /\ last_issued_token \in 0..MaxToken
    /\ session_max_token \in [Sessions -> 0..MaxToken]
    /\ \A l \in leases : IsLeaseRecord(l)
    /\ active_sessions \in [Accounts -> 0..Cardinality(Sessions)]
    /\ active_frontier_sessions \in [Accounts -> 0..Cardinality(Sessions)]
    /\ readiness \in [Accounts -> ReadinessStates]

\* No two active leases share a fencing token or a session.
NoDoubleLease ==
    \A l1, l2 \in leases :
        (l1 # l2) => (l1.token # l2.token /\ l1.session # l2.session)

\* Fencing tokens are strictly monotonic and never exceed last_issued_token.
FencingMonotonic ==
    /\ next_token = last_issued_token + 1
    /\ \A l \in leases :
        /\ l.token <= last_issued_token
        /\ l.token <= session_max_token[l.session]
    /\ \A s \in Sessions :
        session_max_token[s] <= last_issued_token

\* Per-account active_sessions and active_frontier_sessions always equal live leases.
ActiveCountMatchesLeases ==
    \A a \in Accounts :
        /\ active_sessions[a] =
            Cardinality({l \in leases : l.account = a})
        /\ active_frontier_sessions[a] =
            Cardinality({l \in leases : l.account = a /\ l.tier = "frontier"})

\* Active counters are never negative and frontier count never exceeds total active count.
NonNegativeCounts ==
    \A a \in Accounts :
        /\ active_sessions[a] >= 0
        /\ active_frontier_sessions[a] >= 0
        /\ active_frontier_sessions[a] <= active_sessions[a]

\* Temporal action property: fencing token counters never decrease.
FencingMonotonicStep ==
    [][
        /\ next_token' >= next_token
        /\ last_issued_token' >= last_issued_token
        /\ \A s \in Sessions : session_max_token'[s] >= session_max_token[s]
    ]_vars

=============================================================================
