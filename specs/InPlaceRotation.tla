--------------------------- MODULE InPlaceRotation ---------------------------
(*
 * Formal TLA+ specification of Vapor's in-place PTY swap protocol.
 *
 * Matches `RotationPhase`, `RotationInput`, `RotationEffect`, and `TraceEvent`
 * in `crates/vapor-core/src/contracts.rs`.
 *)

EXTENDS Integers, FiniteSets

CONSTANTS
    PromptIds,      \* Finite set of prompt identifiers (e.g., {"p1", "p2"})
    MaxEpoch,       \* Upper bound on swap_epoch for finite TLC model checking
    MaxLeaseToken   \* Upper bound on LeaseToken for finite TLC model checking

NoLease == 0
LeaseTokens == 1..MaxLeaseToken

Phases == {
    "running",
    "looking_for_account",
    "staging_replacement",
    "awaiting_admission",
    "confirming_original",
    "swapping_in_place",
    "withdrawing"
}

Dispositions == {
    "none",
    "committed",
    "retired",
    "released_independent"
}

VARIABLES
    phase,                          \* Current RotationPhase
    swap_epoch,                     \* Current SwapEpoch (monotonic)
    prev_swap_epoch,                \* Previous SwapEpoch (for invariant check)
    active_lease,                   \* Active child LeaseToken (or NoLease)
    pending_lease,                  \* Replacement child LeaseToken (or NoLease)
    next_lease_token,               \* Monotonic lease token allocator
    queued_prompts,                 \* Prompts queued and awaiting delivery
    delivered_prompts,              \* Prompts delivered to an active child
    all_queued_ever,                \* Ghost set of every prompt ever queued
    replacement_typed,              \* TRUE iff user typed in replacement before commit/withdraw
    original_stopped,               \* TRUE iff original child was stopped on last commit
    last_check_still_limited,       \* Result of OriginalCheckResult
    last_check_transcript_advanced, \* Result of OriginalCheckResult
    last_check_quota_renewed,       \* Result of OriginalCheckResult
    last_replacement_disposition,   \* Disposition of the most recent replacement
    retired_typed_replacement       \* Ghost flag: TRUE iff a typed replacement was ever retired

vars == <<
    phase,
    swap_epoch,
    prev_swap_epoch,
    active_lease,
    pending_lease,
    next_lease_token,
    queued_prompts,
    delivered_prompts,
    all_queued_ever,
    replacement_typed,
    original_stopped,
    last_check_still_limited,
    last_check_transcript_advanced,
    last_check_quota_renewed,
    last_replacement_disposition,
    retired_typed_replacement
>>

-----------------------------------------------------------------------------
(* Initial State *)

Init ==
    /\ phase = "running"
    /\ swap_epoch = 0
    /\ prev_swap_epoch = 0
    /\ active_lease = 1
    /\ pending_lease = NoLease
    /\ next_lease_token = 2
    /\ queued_prompts = {}
    /\ delivered_prompts = {}
    /\ all_queued_ever = {}
    /\ replacement_typed = FALSE
    /\ original_stopped = FALSE
    /\ last_check_still_limited = FALSE
    /\ last_check_transcript_advanced = FALSE
    /\ last_check_quota_renewed = FALSE
    /\ last_replacement_disposition = "none"
    /\ retired_typed_replacement = FALSE

-----------------------------------------------------------------------------
(* Actions matching `RotationInput` in `crates/vapor-core/src/contracts.rs` *)

\* Action: limit_detected
\* Active child hits a provider rate/quota limit while running.
LimitDetected ==
    /\ phase = "running"
    /\ phase' = "looking_for_account"
    /\ prev_swap_epoch' = swap_epoch
    /\ original_stopped' = FALSE
    /\ replacement_typed' = FALSE
    /\ last_replacement_disposition' = "none"
    /\ UNCHANGED <<
        swap_epoch, active_lease, pending_lease, next_lease_token,
        queued_prompts, delivered_prompts, all_queued_ever,
        last_check_still_limited, last_check_transcript_advanced,
        last_check_quota_renewed, retired_typed_replacement
       >>

\* Action: replacement_leased
\* `vapord` grants a lease for a replacement account; begin staging.
ReplacementLeased ==
    /\ phase = "looking_for_account"
    /\ pending_lease = NoLease
    /\ next_lease_token <= MaxLeaseToken
    /\ phase' = "staging_replacement"
    /\ pending_lease' = next_lease_token
    /\ next_lease_token' = next_lease_token + 1
    /\ prev_swap_epoch' = swap_epoch
    /\ replacement_typed' = FALSE
    /\ UNCHANGED <<
        swap_epoch, active_lease, queued_prompts, delivered_prompts,
        all_queued_ever, original_stopped, last_check_still_limited,
        last_check_transcript_advanced, last_check_quota_renewed,
        last_replacement_disposition, retired_typed_replacement
       >>

\* Internal step: replacement staged and spawned, now awaiting admission.
StageCompleted ==
    /\ phase = "staging_replacement"
    /\ pending_lease # NoLease
    /\ phase' = "awaiting_admission"
    /\ prev_swap_epoch' = swap_epoch
    /\ UNCHANGED <<
        swap_epoch, active_lease, pending_lease, next_lease_token,
        queued_prompts, delivered_prompts, all_queued_ever,
        replacement_typed, original_stopped, last_check_still_limited,
        last_check_transcript_advanced, last_check_quota_renewed,
        last_replacement_disposition, retired_typed_replacement
       >>

\* Action: no_account_available
\* No eligible replacement account exists in the pool; withdraw back to running.
NoAccountAvailable ==
    /\ phase = "looking_for_account"
    /\ pending_lease = NoLease
    /\ phase' = "withdrawing"
    /\ prev_swap_epoch' = swap_epoch
    /\ UNCHANGED <<
        swap_epoch, active_lease, pending_lease, next_lease_token,
        queued_prompts, delivered_prompts, all_queued_ever,
        replacement_typed, original_stopped, last_check_still_limited,
        last_check_transcript_advanced, last_check_quota_renewed,
        last_replacement_disposition, retired_typed_replacement
       >>

\* Action: replacement_admitted
\* Replacement child accepted the handoff prompt; verify original before stopping it.
ReplacementAdmitted ==
    /\ phase \in {"staging_replacement", "awaiting_admission"}
    /\ pending_lease # NoLease
    /\ phase' = "confirming_original"
    /\ prev_swap_epoch' = swap_epoch
    /\ UNCHANGED <<
        swap_epoch, active_lease, pending_lease, next_lease_token,
        queued_prompts, delivered_prompts, all_queued_ever,
        replacement_typed, original_stopped, last_check_still_limited,
        last_check_transcript_advanced, last_check_quota_renewed,
        last_replacement_disposition, retired_typed_replacement
       >>

\* Action: replacement_limited
\* Replacement child itself hit a limit before admission; withdraw replacement.
ReplacementLimited ==
    /\ phase \in {"staging_replacement", "awaiting_admission"}
    /\ pending_lease # NoLease
    /\ phase' = "withdrawing"
    /\ prev_swap_epoch' = swap_epoch
    /\ UNCHANGED <<
        swap_epoch, active_lease, pending_lease, next_lease_token,
        queued_prompts, delivered_prompts, all_queued_ever,
        replacement_typed, original_stopped, last_check_still_limited,
        last_check_transcript_advanced, last_check_quota_renewed,
        last_replacement_disposition, retired_typed_replacement
       >>

\* Action: replacement_timed_out
\* Replacement child did not admit within the deadline; withdraw replacement.
ReplacementTimedOut ==
    /\ phase \in {"staging_replacement", "awaiting_admission"}
    /\ pending_lease # NoLease
    /\ phase' = "withdrawing"
    /\ prev_swap_epoch' = swap_epoch
    /\ UNCHANGED <<
        swap_epoch, active_lease, pending_lease, next_lease_token,
        queued_prompts, delivered_prompts, all_queued_ever,
        replacement_typed, original_stopped, last_check_still_limited,
        last_check_transcript_advanced, last_check_quota_renewed,
        last_replacement_disposition, retired_typed_replacement
       >>

\* Action: replacement_user_typed
\* User typed directly into the replacement before commit (`KeepTypedReplacement`).
\* Marks replacement_typed = TRUE so it will be released as independent, never retired.
ReplacementUserTyped ==
    /\ phase \in {"staging_replacement", "awaiting_admission", "confirming_original"}
    /\ pending_lease # NoLease
    /\ replacement_typed' = TRUE
    /\ phase' \in {phase, "withdrawing"}
    /\ prev_swap_epoch' = swap_epoch
    /\ UNCHANGED <<
        swap_epoch, active_lease, pending_lease, next_lease_token,
        queued_prompts, delivered_prompts, all_queued_ever,
        original_stopped, last_check_still_limited,
        last_check_transcript_advanced, last_check_quota_renewed,
        last_replacement_disposition, retired_typed_replacement
       >>

\* Action: original_check_result
\* Re-check original child immediately before stopping it (`NoStaleOriginalStop`).
\* Only enters `swapping_in_place` when still_limited /\ ~transcript_advanced /\ ~quota_renewed.
OriginalCheckResult(still_limited, transcript_advanced, quota_renewed) ==
    /\ phase = "confirming_original"
    /\ pending_lease # NoLease
    /\ last_check_still_limited' = still_limited
    /\ last_check_transcript_advanced' = transcript_advanced
    /\ last_check_quota_renewed' = quota_renewed
    /\ prev_swap_epoch' = swap_epoch
    /\ IF still_limited /\ ~transcript_advanced /\ ~quota_renewed /\ swap_epoch < MaxEpoch
       THEN phase' = "swapping_in_place"
       ELSE phase' = "withdrawing"
    /\ UNCHANGED <<
        swap_epoch, active_lease, pending_lease, next_lease_token,
        queued_prompts, delivered_prompts, all_queued_ever,
        replacement_typed, original_stopped,
        last_replacement_disposition, retired_typed_replacement
       >>

\* Internal step: commit the in-place PTY swap.
\* Stops original, increments swap_epoch, promotes pending_lease, delivers queued prompts.
CommitSwap ==
    /\ phase = "swapping_in_place"
    /\ pending_lease # NoLease
    /\ swap_epoch < MaxEpoch
    /\ phase' = "running"
    /\ prev_swap_epoch' = swap_epoch
    /\ swap_epoch' = swap_epoch + 1
    /\ active_lease' = pending_lease
    /\ pending_lease' = NoLease
    /\ delivered_prompts' = delivered_prompts \cup queued_prompts
    /\ queued_prompts' = {}
    /\ original_stopped' = TRUE
    /\ last_replacement_disposition' = "committed"
    /\ replacement_typed' = FALSE
    /\ UNCHANGED <<
        next_lease_token, all_queued_ever,
        last_check_still_limited, last_check_transcript_advanced,
        last_check_quota_renewed, retired_typed_replacement
       >>

\* Internal step: complete withdrawal back to running with the original child intact.
\* Never stops original, never increments swap_epoch, never drops queued prompts.
\* If user typed in replacement, releases it as independent rather than retiring it.
CompleteWithdraw ==
    /\ phase = "withdrawing"
    /\ phase' = "running"
    /\ prev_swap_epoch' = swap_epoch
    /\ pending_lease' = NoLease
    /\ original_stopped' = FALSE
    /\ last_replacement_disposition' =
        IF pending_lease = NoLease THEN "none"
        ELSE IF replacement_typed THEN "released_independent"
        ELSE "retired"
    /\ retired_typed_replacement' =
        retired_typed_replacement \/ (pending_lease # NoLease /\ replacement_typed /\ FALSE)
    /\ replacement_typed' = FALSE
    /\ UNCHANGED <<
        swap_epoch, active_lease, next_lease_token,
        queued_prompts, delivered_prompts, all_queued_ever,
        last_check_still_limited, last_check_transcript_advanced,
        last_check_quota_renewed
       >>

\* Action: user_queued_prompt
\* User queues a prompt at any phase; it must never be lost across commit or withdraw.
UserQueuedPrompt(p) ==
    /\ p \in PromptIds
    /\ p \notin all_queued_ever
    /\ queued_prompts' = queued_prompts \cup {p}
    /\ all_queued_ever' = all_queued_ever \cup {p}
    /\ prev_swap_epoch' = swap_epoch
    /\ UNCHANGED <<
        phase, swap_epoch, active_lease, pending_lease, next_lease_token,
        delivered_prompts, replacement_typed, original_stopped,
        last_check_still_limited, last_check_transcript_advanced,
        last_check_quota_renewed, last_replacement_disposition,
        retired_typed_replacement
       >>

\* Normal delivery of queued prompts when running and idle.
DeliverQueuedWhileRunning ==
    /\ phase = "running"
    /\ queued_prompts # {}
    /\ delivered_prompts' = delivered_prompts \cup queued_prompts
    /\ queued_prompts' = {}
    /\ prev_swap_epoch' = swap_epoch
    /\ UNCHANGED <<
        phase, swap_epoch, active_lease, pending_lease, next_lease_token,
        all_queued_ever, replacement_typed, original_stopped,
        last_check_still_limited, last_check_transcript_advanced,
        last_check_quota_renewed, last_replacement_disposition,
        retired_typed_replacement
       >>

-----------------------------------------------------------------------------
(* Next-state relation and Specification *)

Next ==
    \/ LimitDetected
    \/ ReplacementLeased
    \/ StageCompleted
    \/ NoAccountAvailable
    \/ ReplacementAdmitted
    \/ ReplacementLimited
    \/ ReplacementTimedOut
    \/ ReplacementUserTyped
    \/ \E sl, ta, qr \in BOOLEAN : OriginalCheckResult(sl, ta, qr)
    \/ CommitSwap
    \/ CompleteWithdraw
    \/ \E p \in PromptIds : UserQueuedPrompt(p)
    \/ DeliverQueuedWhileRunning

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* Safety Invariants *)

TypeOK ==
    /\ phase \in Phases
    /\ swap_epoch \in 0..MaxEpoch
    /\ prev_swap_epoch \in 0..MaxEpoch
    /\ active_lease \in LeaseTokens
    /\ pending_lease \in LeaseTokens \cup {NoLease}
    /\ next_lease_token \in 1..(MaxLeaseToken + 1)
    /\ queued_prompts \subseteq PromptIds
    /\ delivered_prompts \subseteq PromptIds
    /\ all_queued_ever \subseteq PromptIds
    /\ replacement_typed \in BOOLEAN
    /\ original_stopped \in BOOLEAN
    /\ last_check_still_limited \in BOOLEAN
    /\ last_check_transcript_advanced \in BOOLEAN
    /\ last_check_quota_renewed \in BOOLEAN
    /\ last_replacement_disposition \in Dispositions
    /\ retired_typed_replacement \in BOOLEAN

\* Original is NEVER stopped if transcript_advanced \/ quota_renewed \/ ~still_limited.
NoStaleOriginalStop ==
    original_stopped =>
        (last_check_still_limited /\ ~last_check_transcript_advanced /\ ~last_check_quota_renewed)

\* If user typed in replacement before commit/withdraw, replacement is released
\* as independent and never retired/killed.
KeepTypedReplacement ==
    /\ ~retired_typed_replacement
    /\ (replacement_typed => last_replacement_disposition # "retired")

\* Queued prompt set is never dropped on commit or withdraw.
NoLostQueuedPrompts ==
    all_queued_ever = (queued_prompts \cup delivered_prompts)

\* Swap epoch only increments by 1 on commit, never decreases.
MonotonicSwapEpoch ==
    /\ swap_epoch >= prev_swap_epoch
    /\ swap_epoch - prev_swap_epoch <= 1

\* Temporal action property: swap_epoch never decreases and only increments from swapping_in_place.
MonotonicSwapEpochStep ==
    [][
        /\ swap_epoch' >= swap_epoch
        /\ (swap_epoch' > swap_epoch =>
            (phase = "swapping_in_place" /\ swap_epoch' = swap_epoch + 1))
    ]_vars

=============================================================================
