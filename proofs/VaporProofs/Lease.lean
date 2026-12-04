/-!
# Vapor Pool Lease & Fencing Formalization

Formalizes `PoolState` (`accounts`, `leases`, `nextToken`), lease operations
(`acquire`, `release`, `expire`), and frontier concurrency caps (`frontierCap`).
Proves monotonic fencing tokens, lease count conservation/idempotency on release,
and preservation of per-account frontier session caps.
-/

namespace VaporProofs

/-- Logical model tier for a leased session. -/
inductive ModelTier where
  | Frontier
  | Standard
  | Hydrogen
deriving DecidableEq, Repr

/-- Enrolled account summary in the pool state. -/
structure AccountEntry where
  id    : String
  ready : Bool
deriving DecidableEq, Repr

/-- Active lease binding a session to a pooled account with a monotonic fencing token. -/
structure Lease where
  token          : Nat
  sessionId      : String
  hostId         : String
  accountId      : String
  tier           : ModelTier
  acquiredAtSecs : Nat
  expiresAtSecs  : Nat
deriving DecidableEq, Repr

/-- Pool state maintained by `vapord`. -/
structure PoolState where
  accounts  : List AccountEntry
  leases    : List Lease
  nextToken : Nat
deriving DecidableEq, Repr

/-- Predicate: every live lease token is strictly less than `nextToken`. -/
def allTokensBelowNext (s : PoolState) : Prop :=
  ∀ l ∈ s.leases, l.token < s.nextToken

/-- Predicate: all live leases have pairwise distinct fencing tokens. -/
def tokensUnique (s : PoolState) : Prop :=
  (s.leases.map Lease.token).Nodup

/-- Number of active `Frontier`-tier leases currently held for `accountId`. -/
def activeFrontier (s : PoolState) (accountId : String) : Nat :=
  (s.leases.filter fun l => l.accountId == accountId && l.tier == ModelTier.Frontier).length

/-- Frontier concurrency cap invariant for a given account. -/
def frontierCap (s : PoolState) (accountId : String) (cap : Nat) : Prop :=
  activeFrontier s accountId ≤ cap

/-- Acquire a new lease, issuing `s.nextToken` and incrementing `nextToken`. -/
def acquire (s : PoolState) (sessionId hostId accountId : String)
    (tier : ModelTier) (nowSecs ttlSecs : Nat) : PoolState × Lease :=
  let lease : Lease :=
    { token := s.nextToken
      sessionId := sessionId
      hostId := hostId
      accountId := accountId
      tier := tier
      acquiredAtSecs := nowSecs
      expiresAtSecs := nowSecs + ttlSecs }
  ({ s with leases := lease :: s.leases, nextToken := s.nextToken + 1 }, lease)

/-- Release a lease by its fencing token. Unknown/stale tokens are a no-op. -/
def release (s : PoolState) (token : Nat) : PoolState :=
  { s with leases := s.leases.filter fun l => l.token != token }

/-- Expire all leases whose `expiresAtSecs ≤ nowSecs`. -/
def expire (s : PoolState) (nowSecs : Nat) : PoolState :=
  { s with leases := s.leases.filter fun l => decide (nowSecs < l.expiresAtSecs) }

-- Auxiliary list lemmas for `release` conservation.

private theorem filter_neq_length_of_mem_nodup {ls : List Lease} {tok : Nat}
    (hNodup : (ls.map Lease.token).Nodup)
    (hMem : ∃ l ∈ ls, l.token = tok) :
    (ls.filter fun l => l.token != tok).length + 1 = ls.length := by
  induction ls with
  | nil =>
    rcases hMem with ⟨_, h, _⟩
    cases h
  | cons hd tl ih =>
    simp only [List.map_cons, List.nodup_cons] at hNodup
    rcases hNodup with ⟨hNotMem, hTlNodup⟩
    by_cases hEq : hd.token = tok
    · -- `hd` is the unique lease with `token = tok`; none in `tl` match.
      have hNoneInTl : ∀ l ∈ tl, (l.token != tok) = true := by
        intro l hl
        have hNe : l.token ≠ tok := by
          intro heq
          apply hNotMem
          rw [hEq, ← heq]
          exact List.mem_map_of_mem hl
        simp [bne, hNe]
      have hFilterTl : (tl.filter fun l => l.token != tok) = tl :=
        List.filter_eq_self.mpr hNoneInTl
      simp [hEq, hFilterTl]
    · -- `hd` is kept; the matching lease must be in `tl`.
      have hMemTl : ∃ l ∈ tl, l.token = tok := by
        rcases hMem with ⟨l, hl, hltok⟩
        rcases List.mem_cons.mp hl with rfl | hl'
        · exact absurd hltok hEq
        · exact ⟨l, hl', hltok⟩
      have hStep := ih hTlNodup hMemTl
      have hBne : (hd.token != tok) = true := by simp [bne, hEq]
      simp [hBne]
      omega

private theorem filter_neq_eq_self_of_not_mem {ls : List Lease} {tok : Nat}
    (hNone : ∀ l ∈ ls, l.token ≠ tok) :
    (ls.filter fun l => l.token != tok) = ls := by
  apply List.filter_eq_self.mpr
  intro l hl
  simp [bne, hNone l hl]

/-- `acquire` strictly increases `nextToken`, assigns `s.nextToken` to the new lease,
and preserves both `allTokensBelowNext` and `tokensUnique`. -/
theorem acquire_preserves_fencing_monotonic
    (s : PoolState) (sessionId hostId accountId : String)
    (tier : ModelTier) (nowSecs ttlSecs : Nat)
    (hInv : allTokensBelowNext s) :
    let res := acquire s sessionId hostId accountId tier nowSecs ttlSecs
    s.nextToken < res.1.nextToken ∧
    res.2.token = s.nextToken ∧
    allTokensBelowNext res.1 := by
  refine ⟨Nat.lt_succ_self s.nextToken, rfl, ?_⟩
  intro l hl
  simp only [acquire, List.mem_cons] at hl
  rcases hl with rfl | hl'
  · exact Nat.lt_succ_self s.nextToken
  · exact Nat.lt_trans (hInv l hl') (Nat.lt_succ_self s.nextToken)

/-- `acquire` also preserves pairwise uniqueness of live lease tokens. -/
theorem acquire_preserves_tokensUnique
    (s : PoolState) (sessionId hostId accountId : String)
    (tier : ModelTier) (nowSecs ttlSecs : Nat)
    (hInv : allTokensBelowNext s) (hUniq : tokensUnique s) :
    tokensUnique (acquire s sessionId hostId accountId tier nowSecs ttlSecs).1 := by
  simp only [tokensUnique, acquire, List.map_cons, List.nodup_cons]
  refine ⟨?_, hUniq⟩
  intro hMem
  rcases List.mem_map.mp hMem with ⟨l, hl, hEq⟩
  have hLt := hInv l hl
  rw [hEq] at hLt
  exact Nat.lt_irrefl _ hLt

/-- Releasing a live lease decrements live lease count by exactly 1; releasing an
unknown or stale token is a no-op (idempotent). -/
theorem release_conserves_count (s : PoolState) (tok : Nat) (hUniq : tokensUnique s) :
    ((∃ l ∈ s.leases, l.token = tok) → (release s tok).leases.length + 1 = s.leases.length) ∧
    ((∀ l ∈ s.leases, l.token ≠ tok) → release s tok = s) := by
  constructor
  · intro hLive
    exact filter_neq_length_of_mem_nodup hUniq hLive
  · intro hStale
    cases s with
    | mk accounts leases nextToken =>
      simp only [release]
      congr 1
      exact filter_neq_eq_self_of_not_mem hStale

/-- Acquiring a `Frontier` lease when `activeFrontier s accountId < cap` preserves
`frontierCap s' accountId cap` (`activeFrontier s' accountId ≤ cap`). -/
theorem frontier_cap_preserved
    (s : PoolState) (sessionId hostId accountId : String)
    (nowSecs ttlSecs cap : Nat)
    (hBelowCap : activeFrontier s accountId < cap) :
    let res := acquire s sessionId hostId accountId ModelTier.Frontier nowSecs ttlSecs
    frontierCap res.1 accountId cap := by
  simp only [frontierCap, activeFrontier, acquire, List.filter_cons, beq_self_eq_true,
    Bool.and_self]
  exact hBelowCap

/-- `expire` preserves monotonic fencing tokens (`allTokensBelowNext`). -/
theorem expire_preserves_fencing_monotonic
    (s : PoolState) (nowSecs : Nat) (hInv : allTokensBelowNext s) :
    allTokensBelowNext (expire s nowSecs) := by
  intro l hl
  have hMem : l ∈ s.leases := (List.mem_filter.mp hl).1
  exact hInv l hMem

/-- `expire` never increases the active frontier count, preserving `frontierCap`. -/
theorem expire_preserves_frontier_cap
    (s : PoolState) (accountId : String) (nowSecs cap : Nat)
    (hCap : frontierCap s accountId cap) :
    frontierCap (expire s nowSecs) accountId cap := by
  simp only [frontierCap, activeFrontier, expire] at hCap ⊢
  have hSub :
      ((s.leases.filter fun l => decide (nowSecs < l.expiresAtSecs)).filter
        fun l => l.accountId == accountId && l.tier == ModelTier.Frontier).length ≤
      (s.leases.filter
        fun l => l.accountId == accountId && l.tier == ModelTier.Frontier).length := by
    induction s.leases with
    | nil => simp
    | cons hd tl ih =>
      by_cases hExp : decide (nowSecs < hd.expiresAtSecs) = true
      · by_cases hFr : (hd.accountId == accountId && hd.tier == ModelTier.Frontier) = true
        · simp only [List.filter_cons, hExp, hFr, ↓reduceIte, List.length_cons]
          exact Nat.succ_le_succ ih
        · simp only [List.filter_cons, hExp, hFr, ↓reduceIte, Bool.false_eq_true]
          exact ih
      · by_cases hFr : (hd.accountId == accountId && hd.tier == ModelTier.Frontier) = true
        · simp only [List.filter_cons, hExp, hFr, ↓reduceIte, Bool.false_eq_true, List.length_cons]
          exact Nat.le_succ_of_le ih
        · simp only [List.filter_cons, hExp, hFr, ↓reduceIte, Bool.false_eq_true]
          exact ih
  exact Nat.le_trans hSub hCap

end VaporProofs
