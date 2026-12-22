--------------------------- MODULE WeakenedScopeCap ---------------------------
EXTENDS Naturals, FiniteSets

\* Models the weakened-test scoping (auto / changed_fns / all / off),
\* explicit narrowing (`changed_fns`) vs non-discarding prioritization + cap (`auto`),
\* sites reached only by pre-change tests (`preOnlyBeyond`, e.g. deleted call in an edited test),
\* interruption during beyond checks after scoped mutants have finished,
\* and report count reconciliation + evaluation / exit-code invariants.

CONSTANTS
    DefaultCap,               \* e.g. 2 (scaled down from 200)
    LargeMin,                 \* e.g. 2 (scaled down from 100)
    AutoDiscards,             \* FALSE in production; TRUE in negative variant (old buggy auto)
    IgnoreNarrowedWhenEmpty   \* FALSE in production; TRUE in negative variant (old buggy NoSites)

VARIABLES
    mode,             \* "auto" | "changed_fns" | "all" | "off"
    explicitCap,      \* 0 (none) | 1..2
    scopedCount,      \* 0..2
    allBeyond,        \* 0..4
    narrowPossible,   \* BOOLEAN: all test hunks lie inside changed test fns
    narrowedBeyond,   \* 0..allBeyond: reached by changed test fns in current trace
    preOnlyBeyond,    \* 0..(allBeyond - narrowedBeyond): reached only by pre-change tests
    phase,            \* "init" | "scoped_done" | "planned" | "running" | "done"
    scopedEvaluated,  \* 0..scopedCount
    scopedGap,        \* BOOLEAN
    plannedBeyond,    \* 0..allBeyond: jobs kept after narrowing (before cap)
    narrowedOut,      \* 0..allBeyond: jobs dropped by narrowing
    preOnlyNarrowed,  \* 0..preOnlyBeyond: pre-only jobs dropped by narrowing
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
    preOnlyBeyond, phase, scopedEvaluated, scopedGap, plannedBeyond,
    narrowedOut, preOnlyNarrowed, effectiveTarget, cappedDropped,
    narrowedApplied, beyondEvaluated, beyondKilled, beyondWeakened,
    interrupted, skipReason
>>

params == <<mode, explicitCap, scopedCount, allBeyond, narrowPossible, narrowedBeyond, preOnlyBeyond>>

Init ==
    /\ mode \in {"auto", "changed_fns", "all", "off"}
    /\ explicitCap \in {0, 1, 2}
    /\ scopedCount \in 0..2
    /\ allBeyond \in 0..4
    /\ narrowPossible \in {FALSE, TRUE}
    /\ narrowedBeyond \in 0..allBeyond
    /\ (narrowPossible = FALSE => narrowedBeyond = allBeyond)
    /\ preOnlyBeyond \in 0..(allBeyond - narrowedBeyond)
    /\ phase = "init"
    /\ scopedEvaluated = 0
    /\ scopedGap = FALSE
    /\ plannedBeyond = 0
    /\ narrowedOut = 0
    /\ preOnlyNarrowed = 0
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
    /\ UNCHANGED <<params, plannedBeyond, narrowedOut, preOnlyNarrowed,
                   effectiveTarget, cappedDropped, narrowedApplied,
                   beyondEvaluated, beyondKilled, beyondWeakened,
                   interrupted, skipReason>>

\* Phase 2: plan weakened-test scope and cap.
PlanBeyond ==
    /\ phase = "scoped_done"
    /\ IF mode = "off" THEN
           /\ plannedBeyond' = 0
           /\ narrowedOut' = 0
           /\ preOnlyNarrowed' = 0
           /\ effectiveTarget' = 0
           /\ cappedDropped' = 0
           /\ narrowedApplied' = FALSE
           /\ skipReason' = IF allBeyond > 0 THEN "disabled" ELSE "none"
           /\ phase' = "done"
       ELSE IF allBeyond = 0 THEN
           /\ plannedBeyond' = 0
           /\ narrowedOut' = 0
           /\ preOnlyNarrowed' = 0
           /\ effectiveTarget' = 0
           /\ cappedDropped' = 0
           /\ narrowedApplied' = FALSE
           /\ skipReason' = "none"
           /\ phase' = "done"
       ELSE
           LET autoCap == IF explicitCap > 0 THEN explicitCap ELSE DefaultCap
               isLarge == (allBeyond >= LargeMin) /\ (allBeyond > autoCap \/ allBeyond >= (IF scopedCount = 0 THEN 1 ELSE scopedCount) * 2)
               useNarrow == narrowPossible /\ (mode = "changed_fns" \/ (AutoDiscards /\ mode = "auto" /\ isLarge))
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
               /\ narrowedOut' = allBeyond - afterNarrow
               /\ preOnlyNarrowed' = IF useNarrow THEN preOnlyBeyond ELSE 0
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
    /\ UNCHANGED <<params, scopedEvaluated, scopedGap, plannedBeyond, narrowedOut,
                   preOnlyNarrowed, effectiveTarget, cappedDropped, narrowedApplied,
                   beyondWeakened, interrupted, skipReason>>

StepBeyondWeakened ==
    /\ phase = "running"
    /\ beyondEvaluated < effectiveTarget
    /\ beyondEvaluated' = beyondEvaluated + 1
    /\ beyondWeakened' = beyondWeakened + 1
    /\ phase' = IF beyondEvaluated + 1 = effectiveTarget THEN "done" ELSE "running"
    /\ UNCHANGED <<params, scopedEvaluated, scopedGap, plannedBeyond, narrowedOut,
                   preOnlyNarrowed, effectiveTarget, cappedDropped, narrowedApplied,
                   beyondKilled, interrupted, skipReason>>

InterruptDuringBeyond ==
    /\ phase = "running"
    /\ interrupted' = TRUE
    /\ phase' = "done"
    /\ UNCHANGED <<params, scopedEvaluated, scopedGap, plannedBeyond, narrowedOut,
                   preOnlyNarrowed, effectiveTarget, cappedDropped, narrowedApplied,
                   beyondEvaluated, beyondKilled, beyondWeakened, skipReason>>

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

\* Derived report state

Ran == scopedEvaluated + beyondEvaluated

IsPartial ==
    interrupted \/ skipReason = "capped" \/ narrowedApplied

Evaluation ==
    IF Ran = 0 THEN
        IF interrupted \/ scopedCount + plannedBeyond > 0 THEN "no_mutants_executed"
        ELSE IF narrowedOut > 0 /\ ~IgnoreNarrowedWhenEmpty THEN "partial"
        ELSE "no_sites"
    ELSE IF IsPartial THEN "partial"
    ELSE "complete"

ExitCode ==
    IF interrupted THEN 143
    ELSE IF scopedGap \/ beyondWeakened > 0 THEN 2
    ELSE IF Evaluation = "no_mutants_executed" THEN 3
    ELSE 0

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
    /\ (phase \in {"running", "done"} /\ mode /= "off") =>
           (effectiveTarget + cappedDropped + narrowedOut = allBeyond)
    /\ (phase = "done" /\ ~interrupted /\ mode /= "off") => (beyondEvaluated = effectiveTarget)

\* Capped never triggers incomplete-baseline exit code 3; it marks Partial evaluation instead.
CappedIsPartialNotExit3 ==
    (phase = "done" /\ skipReason = "capped") =>
        /\ cappedDropped > 0
        /\ (~interrupted => beyondEvaluated = effectiveTarget)
        /\ (~interrupted => ExitCode /= 3)
        /\ (~interrupted => Evaluation = "partial")
        /\ IsPartial

\* When narrowing leaves zero scheduled beyond mutants, none of the dropped beyond mutants execute.
ZeroTargetRunsNoBeyond ==
    (phase = "done" /\ effectiveTarget = 0) =>
        /\ beyondEvaluated = 0
        /\ scopedEvaluated = scopedCount

\* Narrowing is never applied when narrowPossible is FALSE.
SafeNarrowing ==
    narrowedApplied => narrowPossible

\* Auto mode never drops pre-change-only reached sites via narrowing.
AutoKeepsPreOnly ==
    mode = "auto" => preOnlyNarrowed = 0

\* Auto mode checks every beyond mutant when it fits within the cap.
AutoWithinCapChecksAll ==
    (phase = "done" /\ mode = "auto" /\ ~interrupted /\ cappedDropped = 0) =>
        beyondEvaluated = allBeyond

\* Any dropped beyond mutant (via narrowing or cap) never reports no_sites or complete.
NoSilentDrop ==
    (phase = "done" /\ narrowedOut + cappedDropped > 0) =>
        Evaluation \notin {"no_sites", "complete"}

=============================================================================
