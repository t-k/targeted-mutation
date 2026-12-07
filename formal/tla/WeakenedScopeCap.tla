--------------------------- MODULE WeakenedScopeCap ---------------------------
EXTENDS Naturals, FiniteSets

\* Models the weakened-test scoping (auto / changed_fns / all / off),
\* automatic narrowing to changed test functions, cap enforcement (Capped),
\* interruption during beyond checks after scoped mutants have finished,
\* and report count reconciliation + exit-code / partial-evaluation invariants.

CONSTANTS
    DefaultCap,       \* e.g. 2 (scaled down from 200)
    LargeMin          \* e.g. 2 (scaled down from 100)

VARIABLES
    mode,             \* "auto" | "changed_fns" | "all" | "off"
    explicitCap,      \* 0 (none) | 1..3
    scopedCount,      \* 0..2
    allBeyond,        \* 0..4
    narrowPossible,   \* BOOLEAN: all test hunks lie inside changed test fns
    narrowedBeyond,   \* 0..allBeyond
    phase,            \* "init" | "scoped_done" | "planned" | "running" | "done"
    scopedEvaluated,  \* 0..scopedCount
    scopedGap,        \* BOOLEAN
    plannedBeyond,    \* 0..allBeyond: jobs kept after narrowing (before cap)
    effectiveTarget,  \* 0..plannedBeyond: jobs actually scheduled after cap
    cappedDropped,    \* 0..plannedBeyond: jobs dropped by cap
    narrowedApplied,  \* BOOLEAN
    beyondEvaluated,  \* 0..effectiveTarget
    beyondKilled,     \* 0..beyondEvaluated
    beyondWeakened,   \* 0..beyondEvaluated
    interrupted,      \* BOOLEAN
    skipReason        \* "none" | "disabled" | "capped"

vars == <<
    mode, explicitCap, scopedCount, allBeyond, narrowPossible, narrowedBeyond,
    phase, scopedEvaluated, scopedGap, plannedBeyond, effectiveTarget,
    cappedDropped, narrowedApplied, beyondEvaluated, beyondKilled,
    beyondWeakened, interrupted, skipReason
>>

params == <<mode, explicitCap, scopedCount, allBeyond, narrowPossible, narrowedBeyond>>

Init ==
    /\ mode \in {"auto", "changed_fns", "all", "off"}
    /\ explicitCap \in {0, 1, 2}
    /\ scopedCount \in 0..2
    /\ allBeyond \in 0..4
    /\ narrowPossible \in {FALSE, TRUE}
    /\ narrowedBeyond \in 0..allBeyond
    /\ (narrowPossible = FALSE => narrowedBeyond = allBeyond)
    /\ phase = "init"
    /\ scopedEvaluated = 0
    /\ scopedGap = FALSE
    /\ plannedBeyond = 0
    /\ effectiveTarget = 0
    /\ cappedDropped = 0
    /\ narrowedApplied = FALSE
    /\ beyondEvaluated = 0
    /\ beyondKilled = 0
    /\ beyondWeakened = 0
    /\ interrupted = FALSE
    /\ skipReason = "none"

\* Phase 1: scoped mutants always execute before weakened-test checks.
RunScoped ==
    /\ phase = "init"
    /\ scopedEvaluated' = scopedCount
    /\ scopedGap' \in (IF scopedCount > 0 THEN {FALSE, TRUE} ELSE {FALSE})
    /\ phase' = "scoped_done"
    /\ UNCHANGED <<params, plannedBeyond, effectiveTarget, cappedDropped,
                   narrowedApplied, beyondEvaluated, beyondKilled, beyondWeakened,
                   interrupted, skipReason>>

\* Phase 2: plan weakened-test scope and cap.
PlanBeyond ==
    /\ phase = "scoped_done"
    /\ IF mode = "off" THEN
           /\ plannedBeyond' = 0
           /\ effectiveTarget' = 0
           /\ cappedDropped' = 0
           /\ narrowedApplied' = FALSE
           /\ skipReason' = IF allBeyond > 0 THEN "disabled" ELSE "none"
           /\ phase' = "done"
       ELSE IF allBeyond = 0 THEN
           /\ plannedBeyond' = 0
           /\ effectiveTarget' = 0
           /\ cappedDropped' = 0
           /\ narrowedApplied' = FALSE
           /\ skipReason' = "none"
           /\ phase' = "done"
       ELSE
           LET autoCap == IF explicitCap > 0 THEN explicitCap ELSE DefaultCap
               isLarge == (allBeyond >= LargeMin) /\ (allBeyond > autoCap \/ allBeyond >= (IF scopedCount = 0 THEN 1 ELSE scopedCount) * 2)
               useNarrow == (mode = "changed_fns" /\ narrowPossible)
                            \/ (mode = "auto" /\ isLarge /\ narrowPossible)
               afterNarrow == IF useNarrow THEN narrowedBeyond ELSE allBeyond
               activeCap ==
                   IF mode = "auto" THEN
                       IF isLarge \/ explicitCap > 0 THEN autoCap ELSE 0
                   ELSE
                       explicitCap
               scheduled == IF activeCap > 0 /\ afterNarrow > activeCap THEN activeCap ELSE afterNarrow
               dropped == afterNarrow - scheduled
           IN
               /\ narrowedApplied' = useNarrow
               /\ plannedBeyond' = afterNarrow
               /\ effectiveTarget' = scheduled
               /\ cappedDropped' = dropped
               /\ skipReason' = IF dropped > 0 THEN "capped" ELSE "none"
               /\ phase' = IF scheduled = 0 THEN "done" ELSE "running"
    /\ UNCHANGED <<params, scopedEvaluated, scopedGap, beyondEvaluated,
                   beyondKilled, beyondWeakened, interrupted>>

StepBeyondKill ==
    /\ phase = "running"
    /\ beyondEvaluated < effectiveTarget
    /\ beyondEvaluated' = beyondEvaluated + 1
    /\ beyondKilled' = beyondKilled + 1
    /\ phase' = IF beyondEvaluated + 1 = effectiveTarget THEN "done" ELSE "running"
    /\ UNCHANGED <<params, scopedEvaluated, scopedGap, plannedBeyond, effectiveTarget,
                   cappedDropped, narrowedApplied, beyondWeakened, interrupted, skipReason>>

StepBeyondWeakened ==
    /\ phase = "running"
    /\ beyondEvaluated < effectiveTarget
    /\ beyondEvaluated' = beyondEvaluated + 1
    /\ beyondWeakened' = beyondWeakened + 1
    /\ phase' = IF beyondEvaluated + 1 = effectiveTarget THEN "done" ELSE "running"
    /\ UNCHANGED <<params, scopedEvaluated, scopedGap, plannedBeyond, effectiveTarget,
                   cappedDropped, narrowedApplied, beyondKilled, interrupted, skipReason>>

InterruptDuringBeyond ==
    /\ phase = "running"
    /\ interrupted' = TRUE
    /\ phase' = "done"
    /\ UNCHANGED <<params, scopedEvaluated, scopedGap, plannedBeyond, effectiveTarget,
                   cappedDropped, narrowedApplied, beyondEvaluated, beyondKilled,
                   beyondWeakened, skipReason>>

Done ==
    /\ phase = "done"
    /\ UNCHANGED vars

Next ==
    \/ RunScoped
    \/ PlanBeyond
    \/ StepBeyondKill
    \/ StepBeyondWeakened
    \/ InterruptDuringBeyond
    \/ Done

\* Invariants

\* Scoped mutants are always fully evaluated before any beyond mutant runs.
ScopedAlwaysBeforeBeyond ==
    beyondEvaluated > 0 => scopedEvaluated = scopedCount

\* When interrupted during beyond checks, scoped results are preserved.
InterruptPreservesScoped ==
    interrupted => scopedEvaluated = scopedCount

\* Counts reconcile at all times.
CountsReconcile ==
    /\ beyondKilled + beyondWeakened <= beyondEvaluated
    /\ beyondEvaluated <= effectiveTarget
    /\ effectiveTarget + cappedDropped = plannedBeyond
    /\ (phase = "done" /\ ~interrupted /\ mode /= "off") => (beyondEvaluated = effectiveTarget)

\* Capped never triggers incomplete-baseline exit code 3; it marks Partial evaluation instead.
ExitCode ==
    IF interrupted THEN 143
    ELSE IF scopedGap \/ beyondWeakened > 0 THEN 2
    ELSE 0

IsPartial ==
    interrupted \/ skipReason = "capped" \/ narrowedApplied

CappedIsPartialNotExit3 ==
    (phase = "done" /\ skipReason = "capped") =>
        /\ cappedDropped > 0
        /\ (~interrupted => beyondEvaluated = effectiveTarget)
        /\ (~interrupted => ExitCode /= 3)
        /\ IsPartial

\* When narrowing leaves zero scheduled beyond mutants, none of the dropped beyond mutants execute.
ZeroTargetRunsNoBeyond ==
    (phase = "done" /\ effectiveTarget = 0) =>
        /\ beyondEvaluated = 0
        /\ scopedEvaluated = scopedCount

\* Narrowing is never applied when narrowPossible is FALSE.
SafeNarrowing ==
    narrowedApplied => narrowPossible

=============================================================================
