--------------------------- MODULE WeakenedPrecheck ---------------------------
EXTENDS Naturals, FiniteSets

\* Exhaustively models the --since weakened-test lazy precheck, SavedExecutable
\* binary preservation, interruption handling, build-count upper bound, and
\* survivor accounting across all combinations of production diffs, flag settings,
\* beyond candidate counts, and old-test baseline outcomes.
\*
\* The build that puts the tests as they are back may fail (it ran out of time, cargo
\* reused the binary of the tests as they were twice, cargo itself failed). The run then
\* reports what it found, counts the failed build, and leaves every later phase not
\* evaluated, as after an interruption, without being an interrupted run (exit 3).
\* `BailOnFailedRestore = TRUE` is 0.26.0 before the fix: the whole package's result
\* was lost (`ReportAlwaysProduced` fails).

CONSTANT BailOnFailedRestore

VARIABLES
    hasProdChanges,     \* BOOLEAN: any production/manifest/deleted/renamed change from git top
    weakenedEnabled,    \* BOOLEAN: !options.no_weakened_tests && !options.source_only
    beyondCount,        \* 0..3: number of planned beyond jobs
    oldTestsOutcome,    \* "pass" | "fail_or_refused" | "timeout"
    phase,              \* "init" | "scoped_done" | "prechecking"
                        \* | "beyond_rest" | "comparing" | "restoring" | "done"
    builds,             \* instrumented cargo_build() invocations so far
    currentBinSync,     \* BOOLEAN: build_target holds current test binary
    savedExe,           \* BOOLEAN: current binary cloned via SavedExecutable
    interrupted,        \* BOOLEAN: SIGINT/SIGTERM received
    scopedGap,          \* BOOLEAN: whether scoped changes found a gap
    beyondEvaluated,    \* 0..beyondCount: beyond jobs executed against current tests
    beyondKilled,       \* 0..beyondCount: beyond jobs killed by current tests
    beyondSurvived,     \* 0..beyondCount: beyond jobs that survived current tests
    beyondComparedKill, \* 0..beyondCount: beyond survivors killed by old tests (weakened)
    beyondComparedSurv, \* 0..beyondCount: beyond survivors that also survived old tests
    beyondSkipped,      \* 0..beyondCount: unstarted beyond jobs skipped after failed precheck
    beyondNotEval,      \* 0..beyondCount: unstarted beyond jobs left unevaluated by interrupt
    skipReason,         \* "none" | "disabled" | "incompatible" | "prev_failed" | "prev_timeout"
    restoreFailed,      \* BOOLEAN: the build putting the current tests back failed
    later               \* "pending" | "run" | "not_evaluated" | "error": the phases after this one

vars == <<
    hasProdChanges, weakenedEnabled, beyondCount, oldTestsOutcome,
    phase, builds, currentBinSync, savedExe, interrupted, scopedGap,
    beyondEvaluated, beyondKilled, beyondSurvived,
    beyondComparedKill, beyondComparedSurv, beyondSkipped, beyondNotEval,
    skipReason, restoreFailed, later
>>

extra == <<restoreFailed, later>>

Init ==
    /\ hasProdChanges \in {FALSE, TRUE}
    /\ weakenedEnabled \in {FALSE, TRUE}
    /\ beyondCount \in 0..3
    /\ oldTestsOutcome \in {"pass", "fail_or_refused", "timeout"}
    /\ phase = "init"
    /\ builds = 1                  \* Phase 4 initial instrumented build
    /\ currentBinSync = TRUE
    /\ savedExe = FALSE
    /\ interrupted = FALSE
    /\ scopedGap \in (IF hasProdChanges THEN {FALSE, TRUE} ELSE {FALSE})
    /\ beyondEvaluated = 0
    /\ beyondKilled = 0
    /\ beyondSurvived = 0
    /\ beyondComparedKill = 0
    /\ beyondComparedSurv = 0
    /\ beyondSkipped = 0
    /\ beyondNotEval = 0
    /\ skipReason = "none"
    /\ restoreFailed = FALSE
    /\ later = "pending"

params == <<hasProdChanges, weakenedEnabled, beyondCount, oldTestsOutcome>>

\* Run scoped jobs first.
RunScoped ==
    /\ phase = "init"
    /\ IF ~weakenedEnabled THEN
           /\ phase' = "done"
           /\ skipReason' = IF beyondCount > 0 THEN "disabled" ELSE "none"
           /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, interrupted, scopedGap,
                          beyondEvaluated, beyondKilled, beyondSurvived,
                          beyondComparedKill, beyondComparedSurv, beyondSkipped, beyondNotEval>>
       ELSE IF beyondCount = 0 THEN
           /\ phase' = "done"
           /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, interrupted, scopedGap,
                          beyondEvaluated, beyondKilled, beyondSurvived,
                          beyondComparedKill, beyondComparedSurv, beyondSkipped, beyondNotEval, skipReason>>
       ELSE
           /\ phase' = "scoped_done"
           /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, interrupted, scopedGap,
                          beyondEvaluated, beyondKilled, beyondSurvived,
                          beyondComparedKill, beyondComparedSurv, beyondSkipped, beyondNotEval, skipReason>>

InterruptBeforeBeyond ==
    /\ phase = "scoped_done"
    /\ interrupted' = TRUE
    /\ beyondNotEval' = beyondCount - beyondEvaluated
    /\ phase' = "done"
    /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, scopedGap,
                   beyondEvaluated, beyondKilled, beyondSurvived,
                   beyondComparedKill, beyondComparedSurv, beyondSkipped, skipReason>>

\* Step beyond jobs until the first survivor triggers lazy precheck, or all are killed.
StepBeyondBeforePrecheck_Kill ==
    /\ phase = "scoped_done"
    /\ beyondEvaluated < beyondCount
    /\ beyondSurvived = 0
    /\ beyondEvaluated' = beyondEvaluated + 1
    /\ beyondKilled' = beyondKilled + 1
    /\ phase' = IF beyondEvaluated + 1 = beyondCount THEN "done" ELSE "scoped_done"
    /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, interrupted, scopedGap,
                   beyondSurvived, beyondComparedKill, beyondComparedSurv,
                   beyondSkipped, beyondNotEval, skipReason>>

StepBeyondBeforePrecheck_Survive ==
    /\ phase = "scoped_done"
    /\ beyondEvaluated < beyondCount
    /\ beyondSurvived = 0
    /\ beyondEvaluated' = beyondEvaluated + 1
    /\ beyondSurvived' = beyondSurvived + 1
    /\ phase' = "prechecking"
    /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, interrupted, scopedGap,
                   beyondKilled, beyondComparedKill, beyondComparedSurv,
                   beyondSkipped, beyondNotEval, skipReason>>

\* Lazy precheck on first survivor: clone current binary via SavedExecutable, build earlier tests, run baseline.
RunPrecheck ==
    /\ phase = "prechecking"
    /\ savedExe' = TRUE
    /\ builds' = builds + 1        \* Build #2: earlier tests against current code
    /\ currentBinSync' = FALSE
    /\ IF oldTestsOutcome = "pass" THEN
           /\ phase' = IF beyondEvaluated < beyondCount THEN "beyond_rest" ELSE "comparing"
           /\ skipReason' = "none"
           /\ beyondSkipped' = 0
       ELSE IF oldTestsOutcome = "fail_or_refused" /\ hasProdChanges THEN
           /\ phase' = "restoring"
           /\ skipReason' = "incompatible"
           /\ beyondSkipped' = beyondCount - beyondEvaluated
       ELSE IF oldTestsOutcome = "fail_or_refused" /\ ~hasProdChanges THEN
           /\ phase' = "restoring"
           /\ skipReason' = "prev_failed"
           /\ beyondSkipped' = beyondCount - beyondEvaluated
       ELSE
           /\ phase' = "restoring"
           /\ skipReason' = "prev_timeout"
           /\ beyondSkipped' = beyondCount - beyondEvaluated
    /\ UNCHANGED <<extra, params, interrupted, scopedGap, beyondEvaluated, beyondKilled, beyondSurvived,
                   beyondComparedKill, beyondComparedSurv, beyondNotEval>>

InterruptBeforePrecheck ==
    /\ phase = "prechecking"
    /\ interrupted' = TRUE
    /\ beyondNotEval' = beyondCount - beyondEvaluated
    /\ phase' = "done"
    /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, scopedGap,
                   beyondEvaluated, beyondKilled, beyondSurvived,
                   beyondComparedKill, beyondComparedSurv, beyondSkipped, skipReason>>

\* Run remaining beyond jobs against SavedExecutable (current binary) without rebuilding.
StepBeyondRest_Kill ==
    /\ phase = "beyond_rest"
    /\ beyondEvaluated < beyondCount
    /\ beyondEvaluated' = beyondEvaluated + 1
    /\ beyondKilled' = beyondKilled + 1
    /\ phase' = IF beyondEvaluated + 1 = beyondCount THEN "comparing" ELSE "beyond_rest"
    /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, interrupted, scopedGap,
                   beyondSurvived, beyondComparedKill, beyondComparedSurv,
                   beyondSkipped, beyondNotEval, skipReason>>

StepBeyondRest_Survive ==
    /\ phase = "beyond_rest"
    /\ beyondEvaluated < beyondCount
    /\ beyondEvaluated' = beyondEvaluated + 1
    /\ beyondSurvived' = beyondSurvived + 1
    /\ phase' = IF beyondEvaluated + 1 = beyondCount THEN "comparing" ELSE "beyond_rest"
    /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, interrupted, scopedGap,
                   beyondKilled, beyondComparedKill, beyondComparedSurv,
                   beyondSkipped, beyondNotEval, skipReason>>

InterruptDuringBeyondRest ==
    /\ phase = "beyond_rest"
    /\ interrupted' = TRUE
    /\ beyondNotEval' = beyondCount - beyondEvaluated
    /\ phase' = "done"
    /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, scopedGap,
                   beyondEvaluated, beyondKilled, beyondSurvived,
                   beyondComparedKill, beyondComparedSurv, beyondSkipped, skipReason>>

\* Compare surviving beyond mutants against the already-built earlier binary.
StepCompare_KilledByOld ==
    /\ phase = "comparing"
    /\ beyondComparedKill + beyondComparedSurv < beyondSurvived
    /\ beyondComparedKill' = beyondComparedKill + 1
    /\ phase' = IF beyondComparedKill + 1 + beyondComparedSurv = beyondSurvived
                THEN "restoring" ELSE "comparing"
    /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, interrupted, scopedGap,
                   beyondEvaluated, beyondKilled, beyondSurvived,
                   beyondComparedSurv, beyondSkipped, beyondNotEval, skipReason>>

StepCompare_SurvivedOld ==
    /\ phase = "comparing"
    /\ beyondComparedKill + beyondComparedSurv < beyondSurvived
    /\ beyondComparedSurv' = beyondComparedSurv + 1
    /\ phase' = IF beyondComparedKill + beyondComparedSurv + 1 = beyondSurvived
                THEN "restoring" ELSE "comparing"
    /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, interrupted, scopedGap,
                   beyondEvaluated, beyondKilled, beyondSurvived,
                   beyondComparedKill, beyondSkipped, beyondNotEval, skipReason>>

InterruptDuringCompare ==
    /\ phase = "comparing"
    /\ interrupted' = TRUE
    /\ phase' = "done"
    /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, scopedGap,
                   beyondEvaluated, beyondKilled, beyondSurvived,
                   beyondComparedKill, beyondComparedSurv, beyondSkipped, beyondNotEval, skipReason>>

\* Restore current source and build_target binary (Build #3).
RestoreCurrentBuild ==
    /\ phase = "restoring"
    /\ builds' = builds + 1
    /\ currentBinSync' = TRUE
    /\ phase' = "done"
    /\ UNCHANGED <<extra, params, savedExe, interrupted, scopedGap,
                   beyondEvaluated, beyondKilled, beyondSurvived,
                   beyondComparedKill, beyondComparedSurv, beyondSkipped, beyondNotEval, skipReason>>

\* The restore build fails: the binaries are of the tests as they were, or removed.
RestoreCurrentBuildFailed ==
    /\ phase = "restoring"
    /\ builds' = builds + 1
    /\ currentBinSync' = FALSE
    /\ restoreFailed' = TRUE
    /\ phase' = "done"
    /\ later' = IF BailOnFailedRestore THEN "error" ELSE later
    /\ UNCHANGED <<params, savedExe, interrupted, scopedGap,
                   beyondEvaluated, beyondKilled, beyondSurvived,
                   beyondComparedKill, beyondComparedSurv, beyondSkipped, beyondNotEval, skipReason>>

\* What comes after: the audit, the effects, the source mutants and the witnesses run
\* tests on the current binaries, unless the run was interrupted or the tests could not
\* be put back; then they are left not evaluated.
LaterPhases ==
    /\ phase = "done"
    /\ later = "pending"
    /\ later' = IF interrupted \/ restoreFailed THEN "not_evaluated" ELSE "run"
    /\ UNCHANGED <<params, phase, builds, currentBinSync, savedExe, interrupted, scopedGap,
                   beyondEvaluated, beyondKilled, beyondSurvived,
                   beyondComparedKill, beyondComparedSurv, beyondSkipped, beyondNotEval,
                   skipReason, restoreFailed>>

InterruptDuringRestore ==
    /\ phase = "restoring"
    /\ interrupted' = TRUE
    /\ phase' = "done"
    /\ UNCHANGED <<extra, params, builds, currentBinSync, savedExe, scopedGap,
                   beyondEvaluated, beyondKilled, beyondSurvived,
                   beyondComparedKill, beyondComparedSurv, beyondSkipped, beyondNotEval, skipReason>>

Stutter ==
    /\ phase = "done"
    /\ later # "pending"
    /\ UNCHANGED vars

Next ==
    \/ RunScoped
    \/ InterruptBeforeBeyond
    \/ StepBeyondBeforePrecheck_Kill
    \/ StepBeyondBeforePrecheck_Survive
    \/ RunPrecheck
    \/ InterruptBeforePrecheck
    \/ StepBeyondRest_Kill
    \/ StepBeyondRest_Survive
    \/ InterruptDuringBeyondRest
    \/ StepCompare_KilledByOld
    \/ StepCompare_SurvivedOld
    \/ InterruptDuringCompare
    \/ RestoreCurrentBuild
    \/ RestoreCurrentBuildFailed
    \/ LaterPhases
    \/ InterruptDuringRestore
    \/ Stutter

\* Derived report quantities and exit code at completion.
UnchangedNotCompared == beyondSurvived - (beyondComparedKill + beyondComparedSurv)
ReportedBeyondWeakened == beyondComparedKill

ExitCode ==
    IF interrupted THEN 130
    ELSE IF restoreFailed THEN 3
    ELSE IF skipReason \in {"prev_failed", "prev_timeout"} THEN 3
    ELSE IF scopedGap \/ ReportedBeyondWeakened > 0 THEN 2
    ELSE 0

\* Baseline build upper bound:
\* - If 0 beyond mutants survive (or weakened disabled), at most 1 build.
\* - If >= 1 beyond mutant survives, at most 3 builds (identical to legacy Phase 4 + 6c + restore).
OldBuildBudget ==
    IF ~weakenedEnabled \/ beyondSurvived = 0 THEN 1 ELSE 3

BuildBoundInvariant ==
    builds <= OldBuildBudget

\* Every evaluated beyond mutant is either killed or survived; every beyond survivor is
\* partitioned into weakened (killed by old), preexisting (survived old), or unchanged_not_compared.
AccountingInvariant ==
    /\ beyondEvaluated = beyondKilled + beyondSurvived
    /\ beyondComparedKill + beyondComparedSurv <= beyondSurvived
    /\ UnchangedNotCompared >= 0
    /\ (phase = "done" /\ weakenedEnabled) =>
           (beyondEvaluated + beyondSkipped + beyondNotEval = beyondCount)

\* Uncompared beyond survivors are NEVER emitted as changed-line gaps or weakened findings;
\* only mutants proven killed by old tests become weakened findings.
NoFalseFindingInvariant ==
    (skipReason \in {"disabled", "incompatible", "prev_failed", "prev_timeout"}) =>
        ReportedBeyondWeakened = 0

\* Pure test-only changes (!hasProdChanges) where old tests fail are NEVER swallowed as
\* "incompatible" or Clean(0): they exit 3 (incomplete) unless interrupted.
PureTestFailureSoundness ==
    /\ (~hasProdChanges) => (skipReason /= "incompatible")
    /\ (phase = "done" /\ ~interrupted /\ ~hasProdChanges /\ oldTestsOutcome /= "pass" /\ beyondSurvived > 0)
           => ExitCode = 3

\* Non-interrupted completion always leaves currentBinSync = TRUE for downstream phases (effects/rebuild/witness).
CurrentBinaryRestoredInvariant ==
    (phase = "done" /\ ~interrupted /\ ~restoreFailed) => currentBinSync

\* Nothing after this phase runs tests on binaries that are not of the current tests.
LaterPhasesRunOnCurrentBinaries ==
    later = "run" => currentBinSync

\* A failed restore build loses nothing found so far: the run reports, incomplete.
ReportAlwaysProduced ==
    /\ later # "error"
    /\ (restoreFailed /\ later # "pending") =>
           (later = "not_evaluated" /\ (interrupted \/ ExitCode = 3))

\* When canary survivor (#1) hits failed/incompatible precheck, remaining beyond jobs are skipped.
IncompatibleSavesWorkInvariant ==
    (phase = "done" /\ ~interrupted /\ skipReason \in {"incompatible", "prev_failed", "prev_timeout"}
     /\ beyondKilled = 0 /\ beyondCount >= 2)
        => (beyondEvaluated = 1 /\ beyondSkipped = beyondCount - 1)

Spec == Init /\ [][Next]_vars
=============================================================================
