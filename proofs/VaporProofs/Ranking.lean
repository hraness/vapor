/-!
# Vapor Pool Ranking Formalization

Formalizes Vapor's exact integer basis-points (`0..10000`) pool ranking key
(`RankKey`) and proves that the ranking relation forms a deterministic total
order that strictly prioritizes healthy accounts over 5h-demoted accounts and
`Spare` quota bands over `Unknown`, `Even`, and `Short`.
-/

namespace VaporProofs

/-- Maximum basis-points value (100.00%). -/
def bpFull : Nat := 10000

/-- 5-hour demotion threshold in basis points (90.00%). -/
def bpNinetyPercent : Nat := 9000

/-- Exact integer basis-points usage in `0..=10000`. -/
structure BasisPoints where
  val : Nat
  le_full : val ≤ bpFull
deriving DecidableEq, Repr

namespace BasisPoints

def zero : BasisPoints := ⟨0, by decide⟩
def full : BasisPoints := ⟨bpFull, Nat.le_refl _⟩
def ninetyPercent : BasisPoints := ⟨bpNinetyPercent, by decide⟩

/-- Remaining capacity in basis points. -/
def remaining (bp : BasisPoints) : Nat :=
  bpFull - bp.val

/-- Whether a 5-hour usage reading triggers demotion (`>= 9000` bp). -/
def isDemoted (fiveHourUsed : BasisPoints) : Bool :=
  decide (fiveHourUsed.val ≥ bpNinetyPercent)

theorem isDemoted_false_of_lt {bp : BasisPoints} (h : bp.val < bpNinetyPercent) :
    bp.isDemoted = false := by
  simp [isDemoted, Nat.not_le.mpr h]

theorem isDemoted_true_of_ge {bp : BasisPoints} (h : bp.val ≥ bpNinetyPercent) :
    bp.isDemoted = true := by
  simp [isDemoted, h]

end BasisPoints

/-- Weekly quota pacing band, ordered from most preferred (`Spare`) to least (`Short`). -/
inductive QuotaBand where
  | Spare
  | Unknown
  | Even
  | Short
deriving DecidableEq, Repr

namespace QuotaBand

/-- Numeric priority rank of a `QuotaBand` (smaller ranks ahead). -/
def rank : QuotaBand → Nat
  | .Spare   => 0
  | .Unknown => 1
  | .Even    => 2
  | .Short   => 3

theorem rank_injective {a b : QuotaBand} (h : a.rank = b.rank) : a = b := by
  cases a <;> cases b <;> simp [rank] at h ⊢

theorem spare_rank_lt {b : QuotaBand} (h : b ≠ QuotaBand.Spare) :
    QuotaBand.Spare.rank < b.rank := by
  cases b with
  | Spare => exact absurd rfl h
  | Unknown => decide
  | Even => decide
  | Short => decide

end QuotaBand

/-- Canonical deterministic ranking key for a pooled account.

Ordering priority (earlier / smaller key is preferred):
1. `demoted = false` before `demoted = true` (5h usage `< 9000` bp before `>= 9000` bp)
2. `band` in order `Spare < Unknown < Even < Short`
3. Higher `score` ranks ahead of lower `score`
4. Lexicographic `accountId` tie-break (`compare a b = .lt`)
-/
structure RankKey where
  demoted   : Bool
  band      : QuotaBand
  score     : Int
  accountId : String
deriving DecidableEq, Repr

/-- Construct a `RankKey` from an account's 5-hour basis-points usage and metadata. -/
def mkRankKey (fiveHourUsed : BasisPoints) (band : QuotaBand) (score : Int)
    (accountId : String) : RankKey :=
  { demoted := fiveHourUsed.isDemoted
    band := band
    score := score
    accountId := accountId }

/-- Strict ranking order: `rankLt a b` means account `a` ranks strictly ahead of `b`. -/
def rankLt (a b : RankKey) : Prop :=
  (a.demoted = false ∧ b.demoted = true) ∨
  (a.demoted = b.demoted ∧ a.band.rank < b.band.rank) ∨
  (a.demoted = b.demoted ∧ a.band = b.band ∧ b.score < a.score) ∨
  (a.demoted = b.demoted ∧ a.band = b.band ∧ a.score = b.score ∧
    compare a.accountId b.accountId = Ordering.lt)

/-- Non-strict total ranking order: `rankLe a b` means `a` ranks ahead of or equal to `b`. -/
def rankLe (a b : RankKey) : Prop :=
  rankLt a b ∨ a = b

-- Helper lemmas for `String` comparison via `Ord String` (which compares UTF-8 bytes / chars).
private theorem string_compare_irrefl (s : String) : compare s s ≠ Ordering.lt := by
  have h : compare s s = Ordering.eq := Std.ReflCmp.compare_self
  rw [h]
  decide

private theorem string_compare_trans {a b c : String}
    (hab : compare a b = Ordering.lt) (hbc : compare b c = Ordering.lt) :
    compare a c = Ordering.lt :=
  Std.TransCmp.lt_trans hab hbc

private theorem string_compare_trichotomy (a b : String) :
    compare a b = Ordering.lt ∨ a = b ∨ compare b a = Ordering.lt := by
  match h : compare a b with
  | .lt => exact Or.inl rfl
  | .eq => exact Or.inr (Or.inl (Std.LawfulEqCmp.eq_of_compare h))
  | .gt =>
    apply Or.inr ∘ Or.inr
    have hSwap : compare b a = (compare a b).swap :=
      Std.OrientedCmp.eq_swap (cmp := compare) (a := b) (b := a)
    rw [hSwap, h]
    rfl

theorem rankLt_irrefl (a : RankKey) : ¬ rankLt a a := by
  intro h
  rcases h with ⟨h1, h2⟩ | ⟨_, hlt⟩ | ⟨_, _, hlt⟩ | ⟨_, _, _, hlt⟩
  · rw [h1] at h2; cases h2
  · exact Nat.lt_irrefl _ hlt
  · exact Int.lt_irrefl _ hlt
  · exact string_compare_irrefl a.accountId hlt

theorem rankLt_trans {a b c : RankKey} (hab : rankLt a b) (hbc : rankLt b c) :
    rankLt a c := by
  rcases hab with ⟨ha, hb⟩ | ⟨hdab, hbab⟩ | ⟨hdab, hbab, hsab⟩ | ⟨hdab, hbab, hsab, hidab⟩
  · -- a.demoted = false, b.demoted = true
    rcases hbc with ⟨hb', _⟩ | ⟨hdbc, _⟩ | ⟨hdbc, _, _⟩ | ⟨hdbc, _, _, _⟩
    · rw [hb] at hb'; cases hb'
    · exact Or.inl ⟨ha, hdbc ▸ hb⟩
    · exact Or.inl ⟨ha, hdbc ▸ hb⟩
    · exact Or.inl ⟨ha, hdbc ▸ hb⟩
  · -- a.demoted = b.demoted, a.band.rank < b.band.rank
    rcases hbc with ⟨hb, hc⟩ | ⟨hdbc, hbbc⟩ | ⟨hdbc, hbbc, _⟩ | ⟨hdbc, hbbc, _, _⟩
    · exact Or.inl ⟨hdab.trans hb, hc⟩
    · exact Or.inr (Or.inl ⟨hdab.trans hdbc, Nat.lt_trans hbab hbbc⟩)
    · exact Or.inr (Or.inl ⟨hdab.trans hdbc, hbbc ▸ hbab⟩)
    · exact Or.inr (Or.inl ⟨hdab.trans hdbc, hbbc ▸ hbab⟩)
  · -- a.demoted = b.demoted, a.band = b.band, b.score < a.score
    rcases hbc with ⟨hb, hc⟩ | ⟨hdbc, hbbc⟩ | ⟨hdbc, hbbc, hsbc⟩ | ⟨hdbc, hbbc, hsbc, _⟩
    · exact Or.inl ⟨hdab.trans hb, hc⟩
    · exact Or.inr (Or.inl ⟨hdab.trans hdbc, hbab ▸ hbbc⟩)
    · exact Or.inr (Or.inr (Or.inl ⟨hdab.trans hdbc, hbab.trans hbbc, Int.lt_trans hsbc hsab⟩))
    · exact Or.inr (Or.inr (Or.inl ⟨hdab.trans hdbc, hbab.trans hbbc, hsbc ▸ hsab⟩))
  · -- a.demoted = b.demoted, a.band = b.band, a.score = b.score, a.accountId < b.accountId
    rcases hbc with ⟨hb, hc⟩ | ⟨hdbc, hbbc⟩ | ⟨hdbc, hbbc, hsbc⟩ | ⟨hdbc, hbbc, hsbc, hidbc⟩
    · exact Or.inl ⟨hdab.trans hb, hc⟩
    · exact Or.inr (Or.inl ⟨hdab.trans hdbc, hbab ▸ hbbc⟩)
    · exact Or.inr (Or.inr (Or.inl ⟨hdab.trans hdbc, hbab.trans hbbc, hsab ▸ hsbc⟩))
    · exact Or.inr (Or.inr (Or.inr ⟨hdab.trans hdbc, hbab.trans hbbc, hsab.trans hsbc,
        string_compare_trans hidab hidbc⟩))

theorem rankLt_asymm {a b : RankKey} (hab : rankLt a b) (hba : rankLt b a) : False :=
  rankLt_irrefl a (rankLt_trans hab hba)

/-- Reflexivity of `rankLe`. -/
theorem rankLe_refl (a : RankKey) : rankLe a a :=
  Or.inr rfl

/-- Transitivity of `rankLe`. -/
theorem rankLe_trans {a b c : RankKey} (hab : rankLe a b) (hbc : rankLe b c) :
    rankLe a c := by
  rcases hab with hlt1 | rfl
  · rcases hbc with hlt2 | rfl
    · exact Or.inl (rankLt_trans hlt1 hlt2)
    · exact Or.inl hlt1
  · exact hbc

/-- Antisymmetry of `rankLe` (guarantees deterministic tie-breaking). -/
theorem rankLe_antisymm {a b : RankKey} (hab : rankLe a b) (hba : rankLe b a) :
    a = b := by
  rcases hab with hlt1 | rfl
  · rcases hba with hlt2 | heq
    · exact False.elim (rankLt_asymm hlt1 hlt2)
    · exact heq.symm
  · rfl

/-- Totality of `rankLe` (every pair of `RankKey`s is comparable). -/
theorem rankLe_total (a b : RankKey) : rankLe a b ∨ rankLe b a := by
  cases hda : a.demoted <;> cases hdb : b.demoted
  case false.true =>
    exact Or.inl (Or.inl (Or.inl ⟨hda, hdb⟩))
  case true.false =>
    exact Or.inr (Or.inl (Or.inl ⟨hdb, hda⟩))
  all_goals
    have hd : a.demoted = b.demoted := by rw [hda, hdb]
    rcases Nat.lt_trichotomy a.band.rank b.band.rank with hblt | hbeq | hbgt
    · exact Or.inl (Or.inl (Or.inr (Or.inl ⟨hd, hblt⟩)))
    · have hb : a.band = b.band := QuotaBand.rank_injective hbeq
      rcases Int.lt_trichotomy b.score a.score with hslt | hseq | hsgt
      · exact Or.inl (Or.inl (Or.inr (Or.inr (Or.inl ⟨hd, hb, hslt⟩))))
      · have hs : a.score = b.score := hseq.symm
        rcases string_compare_trichotomy a.accountId b.accountId with hidlt | hideq | hidgt
        · exact Or.inl (Or.inl (Or.inr (Or.inr (Or.inr ⟨hd, hb, hs, hidlt⟩))))
        · cases a; cases b
          simp only at hd hb hs hideq
          subst hd hb hs hideq
          exact Or.inl (Or.inr rfl)
        · exact Or.inr (Or.inl (Or.inr (Or.inr (Or.inr ⟨hd.symm, hb.symm, hs.symm, hidgt⟩))))
      · exact Or.inr (Or.inl (Or.inr (Or.inr (Or.inl ⟨hd.symm, hb.symm, hsgt⟩))))
    · exact Or.inr (Or.inl (Or.inr (Or.inl ⟨hd.symm, hbgt⟩)))

/-- Any account with 5-hour usage `< 9000` bp ALWAYS ranks strictly ahead of any
account with 5-hour usage `>= 9000` bp, regardless of band, score, or ID. -/
theorem demoted_always_after_healthy
    (healthyUsed demotedUsed : BasisPoints)
    (hHealthy : healthyUsed.val < bpNinetyPercent)
    (hDemoted : demotedUsed.val ≥ bpNinetyPercent)
    (b1 b2 : QuotaBand) (s1 s2 : Int) (id1 id2 : String) :
    rankLt (mkRankKey healthyUsed b1 s1 id1) (mkRankKey demotedUsed b2 s2 id2) := by
  apply Or.inl
  exact ⟨BasisPoints.isDemoted_false_of_lt hHealthy, BasisPoints.isDemoted_true_of_ge hDemoted⟩

/-- Among non-demoted accounts, `Spare` ALWAYS ranks strictly ahead of `Unknown`,
`Even`, and `Short`, regardless of score or account ID. -/
theorem spare_beats_short
    (u1 u2 : BasisPoints)
    (h1 : u1.val < bpNinetyPercent)
    (h2 : u2.val < bpNinetyPercent)
    (otherBand : QuotaBand) (hOther : otherBand ≠ QuotaBand.Spare)
    (s1 s2 : Int) (id1 id2 : String) :
    rankLt (mkRankKey u1 QuotaBand.Spare s1 id1) (mkRankKey u2 otherBand s2 id2) := by
  apply Or.inr
  apply Or.inl
  refine ⟨?_, QuotaBand.spare_rank_lt hOther⟩
  simp [mkRankKey, BasisPoints.isDemoted_false_of_lt h1, BasisPoints.isDemoted_false_of_lt h2]

end VaporProofs
