#!/usr/bin/env python3
"""
Zero-dependency trace validator for Vapor's `InPlaceRotation.tla` specification.

Reads a JSONL file of `TraceEvent` records emitted by `vapor-core` / `vapor-sim`
and verifies every step against the `InPlaceRotation.tla` transition relation and
safety invariants:
  - TypeOK
  - NoStaleOriginalStop
  - KeepTypedReplacement
  - NoLostQueuedPrompts
  - MonotonicSwapEpoch

Usage:
  python3 specs/validate_trace.py path/to/trace.jsonl
  python3 specs/validate_trace.py --self-test
"""

from __future__ import annotations

import argparse
import json
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Iterable, Optional

PHASES = frozenset(
    {
        "running",
        "looking_for_account",
        "staging_replacement",
        "awaiting_admission",
        "confirming_original",
        "swapping_in_place",
        "withdrawing",
    }
)

VALID_ACTIONS = frozenset(
    {
        "limit_detected",
        "replacement_leased",
        "no_account_available",
        "replacement_admitted",
        "replacement_limited",
        "replacement_timed_out",
        "replacement_user_typed",
        "original_check_result",
        "user_queued_prompt",
    }
)


class TraceViolation(Exception):
    """Raised when a trace step violates the TLA+ spec or an invariant."""

    def __init__(self, step: Any, invariant: str, detail: str) -> None:
        self.step = step
        self.invariant = invariant
        self.detail = detail
        super().__init__(f"step {step}: invariant {invariant} violated: {detail}")


@dataclass
class ValidatorState:
    initialized: bool = False
    last_step: int = -1
    phase: str = "running"
    swap_epoch: int = 0
    active_lease: Optional[int] = None
    pending_lease: Optional[int] = None
    queued_count: int = 0
    replacement_typed: bool = False


def _is_nonneg_int(val: Any) -> bool:
    return isinstance(val, int) and not isinstance(val, bool) and val >= 0


def _is_opt_lease(val: Any) -> bool:
    return val is None or (isinstance(val, int) and not isinstance(val, bool) and val >= 0)


def _check_type_ok(event: dict[str, Any]) -> None:
    step = event.get("step", "<missing>")
    if not isinstance(event, dict):
        raise TraceViolation(step, "TypeOK", "event must be a JSON object")

    required = (
        "step",
        "phase_before",
        "phase_after",
        "swap_epoch",
        "active_lease",
        "pending_lease",
        "queued_count",
        "input",
    )
    for field in required:
        if field not in event:
            raise TraceViolation(step, "TypeOK", f"missing required field '{field}'")

    if not _is_nonneg_int(event["step"]):
        raise TraceViolation(step, "TypeOK", f"step must be non-negative int, got {event['step']!r}")
    if event["phase_before"] not in PHASES:
        raise TraceViolation(step, "TypeOK", f"invalid phase_before: {event['phase_before']!r}")
    if event["phase_after"] not in PHASES:
        raise TraceViolation(step, "TypeOK", f"invalid phase_after: {event['phase_after']!r}")
    if not _is_nonneg_int(event["swap_epoch"]):
        raise TraceViolation(
            step, "TypeOK", f"swap_epoch must be non-negative int, got {event['swap_epoch']!r}"
        )
    if not _is_opt_lease(event["active_lease"]):
        raise TraceViolation(
            step, "TypeOK", f"active_lease must be null or u64, got {event['active_lease']!r}"
        )
    if not _is_opt_lease(event["pending_lease"]):
        raise TraceViolation(
            step, "TypeOK", f"pending_lease must be null or u64, got {event['pending_lease']!r}"
        )
    if not _is_nonneg_int(event["queued_count"]):
        raise TraceViolation(
            step, "TypeOK", f"queued_count must be non-negative int, got {event['queued_count']!r}"
        )

    inp = event["input"]
    if not isinstance(inp, dict) or inp.get("action") not in VALID_ACTIONS:
        raise TraceViolation(
            step, "TypeOK", f"input.action must be one of {sorted(VALID_ACTIONS)}, got {inp!r}"
        )


def _check_typed_replacement_effects(
    step: int, state: ValidatorState, event: dict[str, Any]
) -> None:
    """If optional effects or disposition are logged, verify KeepTypedReplacement."""
    if not state.replacement_typed:
        return
    disposition = event.get("replacement_disposition")
    if disposition == "retired":
        raise TraceViolation(
            step,
            "KeepTypedReplacement",
            "typed replacement was retired instead of released as independent",
        )
    effects = event.get("effects")
    if isinstance(effects, list):
        for eff in effects:
            if isinstance(eff, dict) and eff.get("effect") == "retire_untyped_replacement":
                raise TraceViolation(
                    step,
                    "KeepTypedReplacement",
                    "emitted retire_untyped_replacement after user typed in replacement",
                )


def validate_step(state: ValidatorState, event: dict[str, Any]) -> None:
    _check_type_ok(event)

    step: int = event["step"]
    phase_before: str = event["phase_before"]
    phase_after: str = event["phase_after"]
    swap_epoch: int = event["swap_epoch"]
    active_lease: Optional[int] = event["active_lease"]
    pending_lease: Optional[int] = event["pending_lease"]
    queued_count: int = event["queued_count"]
    inp: dict[str, Any] = event["input"]
    action: str = inp["action"]

    if not state.initialized:
        state.initialized = True
        state.last_step = step - 1
        state.phase = phase_before
        state.swap_epoch = swap_epoch
        state.active_lease = active_lease
        state.pending_lease = None if action == "replacement_leased" else pending_lease
        state.queued_count = queued_count - 1 if action == "user_queued_prompt" and queued_count > 0 else queued_count
        state.replacement_typed = False
    else:
        if step <= state.last_step:
            raise TraceViolation(
                step,
                "TypeOK",
                f"non-monotonic step number: {step} <= previous {state.last_step}",
            )
        if phase_before != state.phase:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"discontinuous trace: phase_before={phase_before!r} != previous phase_after={state.phase!r}",
            )

    prev_epoch = state.swap_epoch
    prev_active = state.active_lease
    prev_pending = state.pending_lease
    prev_queued = state.queued_count

    # MonotonicSwapEpoch: epoch can NEVER decrease.
    if swap_epoch < prev_epoch:
        raise TraceViolation(
            step,
            "MonotonicSwapEpoch",
            f"swap_epoch decreased from {prev_epoch} to {swap_epoch}",
        )

    # Check KeepTypedReplacement against optional logged effects/disposition.
    _check_typed_replacement_effects(step, state, event)

    # Validate exact transition relation per action.
    if action == "user_queued_prompt":
        if phase_after != phase_before:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"user_queued_prompt must not change phase ({phase_before!r} -> {phase_after!r})",
            )
        if swap_epoch != prev_epoch:
            raise TraceViolation(
                step,
                "MonotonicSwapEpoch",
                f"user_queued_prompt must not change swap_epoch ({prev_epoch} -> {swap_epoch})",
            )
        if queued_count != prev_queued + 1:
            raise TraceViolation(
                step,
                "NoLostQueuedPrompts",
                f"user_queued_prompt must increment queued_count ({prev_queued} -> {queued_count})",
            )
        if active_lease != prev_active or pending_lease != prev_pending:
            raise TraceViolation(
                step,
                "TransitionRelation",
                "user_queued_prompt must not mutate active_lease or pending_lease",
            )

    elif action == "limit_detected":
        if phase_before != "running" or phase_after != "looking_for_account":
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"limit_detected requires running -> looking_for_account, got {phase_before!r} -> {phase_after!r}",
            )
        if swap_epoch != prev_epoch:
            raise TraceViolation(
                step,
                "MonotonicSwapEpoch",
                f"limit_detected must not change swap_epoch ({prev_epoch} -> {swap_epoch})",
            )
        if pending_lease is not None:
            raise TraceViolation(
                step, "TransitionRelation", "limit_detected must have pending_lease == null"
            )
        if queued_count != prev_queued:
            raise TraceViolation(
                step,
                "NoLostQueuedPrompts",
                f"limit_detected altered queued_count ({prev_queued} -> {queued_count})",
            )
        state.replacement_typed = False

    elif action == "replacement_leased":
        if phase_before != "looking_for_account" or phase_after not in {
            "staging_replacement",
            "awaiting_admission",
        }:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"replacement_leased requires looking_for_account -> staging_replacement|awaiting_admission, "
                f"got {phase_before!r} -> {phase_after!r}",
            )
        if swap_epoch != prev_epoch:
            raise TraceViolation(
                step,
                "MonotonicSwapEpoch",
                f"replacement_leased must not change swap_epoch ({prev_epoch} -> {swap_epoch})",
            )
        if pending_lease is None:
            raise TraceViolation(
                step, "TransitionRelation", "replacement_leased must set pending_lease"
            )
        lease_obj = inp.get("lease")
        if isinstance(lease_obj, dict) and "token" in lease_obj:
            if pending_lease != lease_obj["token"]:
                raise TraceViolation(
                    step,
                    "TransitionRelation",
                    f"pending_lease ({pending_lease}) != input.lease.token ({lease_obj['token']})",
                )
        if active_lease != prev_active:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"replacement_leased must not change active_lease ({prev_active} -> {active_lease})",
            )
        if queued_count != prev_queued:
            raise TraceViolation(
                step,
                "NoLostQueuedPrompts",
                f"replacement_leased altered queued_count ({prev_queued} -> {queued_count})",
            )
        state.replacement_typed = False

    elif action == "no_account_available":
        if phase_before != "looking_for_account" or phase_after not in {"withdrawing", "running"}:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"no_account_available requires looking_for_account -> withdrawing|running, "
                f"got {phase_before!r} -> {phase_after!r}",
            )
        if swap_epoch != prev_epoch:
            raise TraceViolation(
                step,
                "MonotonicSwapEpoch",
                f"no_account_available must not change swap_epoch ({prev_epoch} -> {swap_epoch})",
            )
        if pending_lease is not None:
            raise TraceViolation(
                step, "TransitionRelation", "no_account_available must leave pending_lease == null"
            )
        if active_lease != prev_active:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"no_account_available must not change active_lease ({prev_active} -> {active_lease})",
            )
        if queued_count != prev_queued:
            raise TraceViolation(
                step,
                "NoLostQueuedPrompts",
                f"no_account_available dropped queued prompts ({prev_queued} -> {queued_count})",
            )
        if phase_after == "running":
            state.replacement_typed = False

    elif action == "replacement_admitted":
        if phase_before not in {"staging_replacement", "awaiting_admission"} or phase_after != "confirming_original":
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"replacement_admitted requires staging_replacement|awaiting_admission -> confirming_original, "
                f"got {phase_before!r} -> {phase_after!r}",
            )
        if swap_epoch != prev_epoch:
            raise TraceViolation(
                step,
                "MonotonicSwapEpoch",
                f"replacement_admitted must not change swap_epoch ({prev_epoch} -> {swap_epoch})",
            )
        if pending_lease is None or (prev_pending is not None and pending_lease != prev_pending):
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"replacement_admitted must preserve pending_lease ({prev_pending} -> {pending_lease})",
            )
        if active_lease != prev_active:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"replacement_admitted must not change active_lease ({prev_active} -> {active_lease})",
            )
        if queued_count != prev_queued:
            raise TraceViolation(
                step,
                "NoLostQueuedPrompts",
                f"replacement_admitted altered queued_count ({prev_queued} -> {queued_count})",
            )

    elif action == "replacement_limited":
        if phase_before not in {"staging_replacement", "awaiting_admission"} or phase_after not in {
            "withdrawing",
            "running",
            "looking_for_account",
        }:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"replacement_limited requires staging_replacement|awaiting_admission -> "
                f"withdrawing|running|looking_for_account, got {phase_before!r} -> {phase_after!r}",
            )
        if swap_epoch != prev_epoch:
            raise TraceViolation(
                step,
                "MonotonicSwapEpoch",
                f"replacement_limited must not change swap_epoch ({prev_epoch} -> {swap_epoch})",
            )
        if phase_after in {"running", "looking_for_account"} and pending_lease is not None:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"replacement_limited -> {phase_after} must clear pending_lease",
            )
        if active_lease != prev_active:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"replacement_limited must not change active_lease ({prev_active} -> {active_lease})",
            )
        if queued_count != prev_queued:
            raise TraceViolation(
                step,
                "NoLostQueuedPrompts",
                f"replacement_limited dropped queued prompts ({prev_queued} -> {queued_count})",
            )
        if phase_after in {"running", "looking_for_account"}:
            state.replacement_typed = False

    elif action == "replacement_timed_out":
        if phase_before not in {"staging_replacement", "awaiting_admission"} or phase_after not in {
            "withdrawing",
            "running",
        }:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"replacement_timed_out requires staging_replacement|awaiting_admission -> "
                f"withdrawing|running, got {phase_before!r} -> {phase_after!r}",
            )
        if swap_epoch != prev_epoch:
            raise TraceViolation(
                step,
                "MonotonicSwapEpoch",
                f"replacement_timed_out must not change swap_epoch ({prev_epoch} -> {swap_epoch})",
            )
        if phase_after == "running" and pending_lease is not None:
            raise TraceViolation(
                step, "TransitionRelation", "replacement_timed_out -> running must clear pending_lease"
            )
        if active_lease != prev_active:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"replacement_timed_out must not change active_lease ({prev_active} -> {active_lease})",
            )
        if queued_count != prev_queued:
            raise TraceViolation(
                step,
                "NoLostQueuedPrompts",
                f"replacement_timed_out dropped queued prompts ({prev_queued} -> {queued_count})",
            )
        if phase_after == "running":
            state.replacement_typed = False

    elif action == "replacement_user_typed":
        if phase_before not in {"staging_replacement", "awaiting_admission", "confirming_original"}:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"replacement_user_typed invalid in phase {phase_before!r}",
            )
        if phase_after not in {phase_before, "withdrawing", "running"}:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"replacement_user_typed invalid target phase {phase_after!r}",
            )
        if swap_epoch != prev_epoch:
            raise TraceViolation(
                step,
                "MonotonicSwapEpoch",
                f"replacement_user_typed must not change swap_epoch ({prev_epoch} -> {swap_epoch})",
            )
        if active_lease != prev_active:
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"replacement_user_typed must not change active_lease ({prev_active} -> {active_lease})",
            )
        if queued_count != prev_queued:
            raise TraceViolation(
                step,
                "NoLostQueuedPrompts",
                f"replacement_user_typed dropped queued prompts ({prev_queued} -> {queued_count})",
            )
        state.replacement_typed = True
        _check_typed_replacement_effects(step, state, event)
        if phase_after == "running":
            if pending_lease is not None:
                raise TraceViolation(
                    step,
                    "TransitionRelation",
                    "replacement_user_typed -> running must clear pending_lease",
                )
            state.replacement_typed = False

    elif action == "original_check_result":
        if phase_before != "confirming_original":
            raise TraceViolation(
                step,
                "TransitionRelation",
                f"original_check_result requires phase_before='confirming_original', got {phase_before!r}",
            )
        for flag in ("still_limited", "transcript_advanced", "quota_renewed"):
            if not isinstance(inp.get(flag), bool):
                raise TraceViolation(
                    step, "TypeOK", f"original_check_result.{flag} must be a boolean"
                )
        still_limited: bool = inp["still_limited"]
        transcript_advanced: bool = inp["transcript_advanced"]
        quota_renewed: bool = inp["quota_renewed"]
        safe_to_stop = still_limited and (not transcript_advanced) and (not quota_renewed)

        if not safe_to_stop:
            # NoStaleOriginalStop: original MUST NOT be stopped.
            if phase_after == "swapping_in_place":
                raise TraceViolation(
                    step,
                    "NoStaleOriginalStop",
                    f"entered swapping_in_place despite still_limited={still_limited}, "
                    f"transcript_advanced={transcript_advanced}, quota_renewed={quota_renewed}",
                )
            if swap_epoch != prev_epoch:
                raise TraceViolation(
                    step,
                    "NoStaleOriginalStop",
                    f"committed swap (epoch {prev_epoch} -> {swap_epoch}) despite "
                    f"still_limited={still_limited}, transcript_advanced={transcript_advanced}, "
                    f"quota_renewed={quota_renewed}",
                )
            if active_lease != prev_active:
                raise TraceViolation(
                    step,
                    "NoStaleOriginalStop",
                    f"replaced active_lease ({prev_active} -> {active_lease}) despite stale original check",
                )
            if phase_after not in {"withdrawing", "running"}:
                raise TraceViolation(
                    step,
                    "TransitionRelation",
                    f"unsafe original_check_result must go to withdrawing|running, got {phase_after!r}",
                )
            if phase_after == "running" and pending_lease is not None:
                raise TraceViolation(
                    step,
                    "TransitionRelation",
                    "withdrawn original_check_result -> running must clear pending_lease",
                )
            if queued_count != prev_queued:
                raise TraceViolation(
                    step,
                    "NoLostQueuedPrompts",
                    f"withdraw on original_check_result dropped queued prompts ({prev_queued} -> {queued_count})",
                )
            if phase_after == "running":
                state.replacement_typed = False
        else:
            # Safe to commit swap (either via swapping_in_place or composed directly to running).
            if phase_after == "swapping_in_place":
                if swap_epoch != prev_epoch:
                    raise TraceViolation(
                        step,
                        "MonotonicSwapEpoch",
                        f"swapping_in_place should not increment epoch before commit ({prev_epoch} -> {swap_epoch})",
                    )
                if queued_count != prev_queued:
                    raise TraceViolation(
                        step,
                        "NoLostQueuedPrompts",
                        f"swapping_in_place altered queued_count ({prev_queued} -> {queued_count})",
                    )
            elif phase_after == "running":
                if swap_epoch != prev_epoch + 1:
                    raise TraceViolation(
                        step,
                        "MonotonicSwapEpoch",
                        f"commit must increment swap_epoch by 1 ({prev_epoch} -> {swap_epoch})",
                    )
                if prev_pending is not None and active_lease != prev_pending:
                    raise TraceViolation(
                        step,
                        "TransitionRelation",
                        f"commit must promote pending_lease ({prev_pending}) to active_lease (got {active_lease})",
                    )
                if pending_lease is not None:
                    raise TraceViolation(
                        step, "TransitionRelation", "commit -> running must clear pending_lease"
                    )
                if queued_count not in (0, prev_queued):
                    raise TraceViolation(
                        step,
                        "NoLostQueuedPrompts",
                        f"commit lost queued prompts ({prev_queued} -> {queued_count})",
                    )
                state.replacement_typed = False
            else:
                raise TraceViolation(
                    step,
                    "TransitionRelation",
                    f"safe original_check_result must go to swapping_in_place|running, got {phase_after!r}",
                )

    state.last_step = step
    state.phase = phase_after
    state.swap_epoch = swap_epoch
    state.active_lease = active_lease
    state.pending_lease = pending_lease
    state.queued_count = queued_count


def validate_events(events: Iterable[dict[str, Any]]) -> int:
    state = ValidatorState()
    count = 0
    for event in events:
        validate_step(state, event)
        count += 1
    return count


def validate_file(path: Path) -> int:
    events: list[dict[str, Any]] = []
    with path.open("r", encoding="utf-8") as fh:
        for line_no, raw in enumerate(fh, start=1):
            line = raw.strip()
            if not line:
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError as exc:
                raise TraceViolation(
                    f"line {line_no}", "TypeOK", f"invalid JSON: {exc}"
                ) from exc
            events.append(obj)
    return validate_events(events)


def _dummy_lease(token: int) -> dict[str, Any]:
    return {
        "token": token,
        "session_id": "s1",
        "host_id": "h1",
        "account_id": f"acct-{token}",
        "provider": "claude",
        "tier": "frontier",
        "acquired_at_secs": 100,
        "expires_at_secs": 400,
    }


def _dummy_handoff() -> dict[str, Any]:
    return {
        "handoff_id": "ho-1",
        "session_id": "s1",
        "cwd": "/tmp",
        "source_provider": "claude",
        "source_account": "acct-1",
        "target_provider": "claude",
        "target_account": "acct-2",
        "active_prompt": None,
        "recent_turns": [],
        "redacted_screen_tail": "",
        "staged_transcript_path": None,
        "watermark": None,
        "continuation_prompt": "continue",
    }


def _dummy_prompt(pid: str) -> dict[str, Any]:
    return {"id": pid, "text": "hello", "has_images": False, "queued_at_secs": 105}


def _run_self_test() -> None:
    # 1. Valid happy-path rotation with queued prompt delivered on commit.
    valid_commit_trace = [
        {
            "step": 1,
            "phase_before": "running",
            "phase_after": "looking_for_account",
            "swap_epoch": 0,
            "active_lease": 1,
            "pending_lease": None,
            "queued_count": 0,
            "input": {"action": "limit_detected", "now_secs": 100, "watermark": None, "reason": "5h limit"},
        },
        {
            "step": 2,
            "phase_before": "looking_for_account",
            "phase_after": "looking_for_account",
            "swap_epoch": 0,
            "active_lease": 1,
            "pending_lease": None,
            "queued_count": 1,
            "input": {"action": "user_queued_prompt", "prompt": _dummy_prompt("p1")},
        },
        {
            "step": 3,
            "phase_before": "looking_for_account",
            "phase_after": "awaiting_admission",
            "swap_epoch": 0,
            "active_lease": 1,
            "pending_lease": 2,
            "queued_count": 1,
            "input": {
                "action": "replacement_leased",
                "now_secs": 101,
                "lease": _dummy_lease(2),
                "handoff": _dummy_handoff(),
            },
        },
        {
            "step": 4,
            "phase_before": "awaiting_admission",
            "phase_after": "confirming_original",
            "swap_epoch": 0,
            "active_lease": 1,
            "pending_lease": 2,
            "queued_count": 1,
            "input": {"action": "replacement_admitted", "now_secs": 102},
        },
        {
            "step": 5,
            "phase_before": "confirming_original",
            "phase_after": "running",
            "swap_epoch": 1,
            "active_lease": 2,
            "pending_lease": None,
            "queued_count": 0,
            "input": {
                "action": "original_check_result",
                "now_secs": 103,
                "still_limited": True,
                "transcript_advanced": False,
                "quota_renewed": False,
            },
        },
    ]
    assert validate_events(valid_commit_trace) == 5

    # 2. Valid withdraw when original transcript advanced (NoStaleOriginalStop preserved,
    #    queued prompts preserved, typed replacement released as independent).
    valid_withdraw_typed = [
        valid_commit_trace[0],
        valid_commit_trace[1],
        valid_commit_trace[2],
        {
            "step": 4,
            "phase_before": "awaiting_admission",
            "phase_after": "awaiting_admission",
            "swap_epoch": 0,
            "active_lease": 1,
            "pending_lease": 2,
            "queued_count": 1,
            "input": {"action": "replacement_user_typed", "now_secs": 102},
        },
        {
            "step": 5,
            "phase_before": "awaiting_admission",
            "phase_after": "confirming_original",
            "swap_epoch": 0,
            "active_lease": 1,
            "pending_lease": 2,
            "queued_count": 1,
            "input": {"action": "replacement_admitted", "now_secs": 103},
        },
        {
            "step": 6,
            "phase_before": "confirming_original",
            "phase_after": "running",
            "swap_epoch": 0,
            "active_lease": 1,
            "pending_lease": None,
            "queued_count": 1,
            "effects": [{"effect": "release_typed_replacement", "lease_token": 2}],
            "input": {
                "action": "original_check_result",
                "now_secs": 104,
                "still_limited": True,
                "transcript_advanced": True,
                "quota_renewed": False,
            },
        },
    ]
    assert validate_events(valid_withdraw_typed) == 6

    # 3. Negative test: NoStaleOriginalStop violation (commit when transcript_advanced=True).
    bad_stale_stop = list(valid_commit_trace[:4]) + [
        {
            "step": 5,
            "phase_before": "confirming_original",
            "phase_after": "running",
            "swap_epoch": 1,
            "active_lease": 2,
            "pending_lease": None,
            "queued_count": 0,
            "input": {
                "action": "original_check_result",
                "now_secs": 103,
                "still_limited": True,
                "transcript_advanced": True,
                "quota_renewed": False,
            },
        }
    ]
    _expect_violation(bad_stale_stop, 5, "NoStaleOriginalStop")

    # 4. Negative test: KeepTypedReplacement violation (retire typed replacement).
    bad_retire_typed = list(valid_withdraw_typed[:5]) + [
        {
            "step": 6,
            "phase_before": "confirming_original",
            "phase_after": "running",
            "swap_epoch": 0,
            "active_lease": 1,
            "pending_lease": None,
            "queued_count": 1,
            "effects": [
                {
                    "effect": "retire_untyped_replacement",
                    "lease_token": 2,
                    "discard_handoff_id": "ho-1",
                }
            ],
            "input": {
                "action": "original_check_result",
                "now_secs": 104,
                "still_limited": False,
                "transcript_advanced": False,
                "quota_renewed": True,
            },
        }
    ]
    _expect_violation(bad_retire_typed, 6, "KeepTypedReplacement")

    # 5. Negative test: NoLostQueuedPrompts violation (drop queued prompt on withdraw).
    bad_lost_queue = list(valid_commit_trace[:3]) + [
        {
            "step": 4,
            "phase_before": "awaiting_admission",
            "phase_after": "running",
            "swap_epoch": 0,
            "active_lease": 1,
            "pending_lease": None,
            "queued_count": 0,
            "input": {"action": "replacement_timed_out", "now_secs": 120},
        }
    ]
    _expect_violation(bad_lost_queue, 4, "NoLostQueuedPrompts")

    # 6. Negative test: MonotonicSwapEpoch violation (epoch decreases).
    bad_epoch = list(valid_commit_trace) + [
        {
            "step": 6,
            "phase_before": "running",
            "phase_after": "looking_for_account",
            "swap_epoch": 0,
            "active_lease": 2,
            "pending_lease": None,
            "queued_count": 0,
            "input": {"action": "limit_detected", "now_secs": 200, "watermark": None, "reason": "limit"},
        }
    ]
    _expect_violation(bad_epoch, 6, "MonotonicSwapEpoch")

    # 7. Negative test: TypeOK violation (unknown phase).
    bad_type = [
        {
            "step": 1,
            "phase_before": "running",
            "phase_after": "bogus_phase",
            "swap_epoch": 0,
            "active_lease": 1,
            "pending_lease": None,
            "queued_count": 0,
            "input": {"action": "limit_detected", "now_secs": 100, "watermark": None, "reason": "limit"},
        }
    ]
    _expect_violation(bad_type, 1, "TypeOK")

    print("validate_trace.py: all 7 self-tests passed (2 valid traces, 5 invariant/type fault detections)")


def _expect_violation(events: list[dict[str, Any]], expected_step: int, expected_invariant: str) -> None:
    try:
        validate_events(events)
    except TraceViolation as exc:
        if exc.step != expected_step or exc.invariant != expected_invariant:
            raise AssertionError(
                f"expected violation (step={expected_step}, invariant={expected_invariant}), "
                f"got (step={exc.step}, invariant={exc.invariant}): {exc.detail}"
            ) from exc
        return
    raise AssertionError(
        f"expected TraceViolation(step={expected_step}, invariant={expected_invariant}), but trace passed"
    )


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        description="Validate Vapor RotationPhase TraceEvent JSONL files against InPlaceRotation.tla."
    )
    parser.add_argument(
        "trace_file",
        nargs="?",
        type=Path,
        help="Path to JSONL file of TraceEvent records",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run built-in positive and negative invariant tests",
    )
    args = parser.parse_args(argv)

    if args.self_test:
        try:
            _run_self_test()
        except Exception as exc:
            print(f"SELF-TEST FAILED: {exc}", file=sys.stderr)
            return 1
        return 0

    if args.trace_file is None:
        parser.error("provide a trace_file path or --self-test")

    try:
        n = validate_file(args.trace_file)
    except TraceViolation as exc:
        print(f"TRACE VALIDATION FAILED: {exc}", file=sys.stderr)
        return 1
    except OSError as exc:
        print(f"ERROR reading {args.trace_file}: {exc}", file=sys.stderr)
        return 2

    print(f"OK: {args.trace_file} ({n} steps validated against InPlaceRotation.tla)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
