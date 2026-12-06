--------------------------- MODULE CompoundWitness ---------------------------
(* A compound witness candidate (several edits that only together survive) is  *)
(* tried only if each component alone is found out. What a component alone    *)
(* comes to (`Outcomes`): the tests fail, run out of time, pass, it does not   *)
(* build, or the run says nothing. A component that runs out of time is found  *)
(* out, as a timed-out mutant is everywhere else (`TimeoutKills`); with        *)
(* `TimeoutKills = FALSE` (0.26.0 before the fix) such a candidate was dropped *)
(* from every count, which `DroppedOnlyIfAComponentSurvives` finds.            *)
EXTENDS Naturals

CONSTANT Attempts, TimeoutKills
VARIABLES phase, source, remaining, paired, leftKilled, rightKilled,
          suitePassed, original, mutant, confirmed, published,
          leftOutcome, rightOutcome, dropped
vars == <<phase, source, remaining, paired, leftKilled, rightKilled,
          suitePassed, original, mutant, confirmed, published,
          leftOutcome, rightOutcome, dropped>>
Values == {"first", "second"}
Outcomes == {"fail", "timeout", "pass", "refused", "unable", "none"}
\* What found a component out on its own.
Killing == IF TimeoutKills THEN {"fail", "timeout"} ELSE {"fail"}
\* A component alone that leaves the candidate without interest: it survives alone.
SurvivesAlone == {"pass", "refused"}

Init ==
    /\ phase = "ready"
    /\ source = "clean"
    /\ remaining = Attempts
    /\ paired = FALSE
    /\ leftKilled = FALSE
    /\ rightKilled = FALSE
    /\ suitePassed = FALSE
    /\ original = "missing"
    /\ mutant = "missing"
    /\ confirmed = FALSE
    /\ published = FALSE
    /\ leftOutcome = "none"
    /\ rightOutcome = "none"
    /\ dropped = FALSE

Begin ==
    /\ phase = "ready"
    /\ remaining > 0
    /\ paired' \in BOOLEAN
    /\ phase' = IF paired' THEN "left" ELSE "suite"
    /\ source' = phase'
    /\ remaining' = remaining - 1
    /\ leftKilled' = FALSE
    /\ rightKilled' = FALSE
    /\ suitePassed' = FALSE
    /\ original' = "missing"
    /\ mutant' = "missing"
    /\ confirmed' = FALSE
    /\ published' = FALSE
    /\ leftOutcome' = "none"
    /\ rightOutcome' = "none"
    /\ dropped' = FALSE

\* The candidate is dropped (in no count) when a component is not found out and the run
\* said something; an "unable" run makes the candidate not evaluated instead.
Left ==
    /\ phase = "left"
    /\ leftOutcome' \in Outcomes \ {"none"}
    /\ leftKilled' = (leftOutcome' \in Killing)
    /\ phase' = IF leftKilled' THEN "right" ELSE "restore"
    /\ source' = IF leftKilled' THEN "right" ELSE source
    /\ dropped' = (~leftKilled' /\ leftOutcome' # "unable")
    /\ UNCHANGED <<remaining, paired, rightKilled, suitePassed, original, mutant, confirmed, published, rightOutcome>>

Right ==
    /\ phase = "right"
    /\ rightOutcome' \in Outcomes \ {"none"}
    /\ rightKilled' = (rightOutcome' \in Killing)
    /\ phase' = IF rightKilled' THEN "suite" ELSE "restore"
    /\ source' = IF rightKilled' THEN "suite" ELSE source
    /\ dropped' = (~rightKilled' /\ rightOutcome' # "unable")
    /\ UNCHANGED <<remaining, paired, leftKilled, suitePassed, original, mutant, confirmed, published, leftOutcome>>

Suite ==
    /\ phase = "suite"
    /\ suitePassed' \in BOOLEAN
    /\ phase' = IF suitePassed' THEN "original" ELSE "restore"
    /\ source' = IF suitePassed' THEN "original" ELSE source
    /\ UNCHANGED <<remaining, paired, leftKilled, rightKilled, original, mutant, confirmed, published, leftOutcome, rightOutcome, dropped>>

Original ==
    /\ phase = "original"
    /\ original' \in Values \cup {"missing"}
    /\ phase' = IF original' \in Values THEN "mutant" ELSE "restore"
    /\ source' = IF phase' = "mutant" THEN "mutant" ELSE source
    /\ UNCHANGED <<remaining, paired, leftKilled, rightKilled, suitePassed, mutant, confirmed, published, leftOutcome, rightOutcome, dropped>>

Mutant ==
    /\ phase = "mutant"
    /\ \E different \in BOOLEAN:
         /\ mutant' \in Values \cup {"missing"}
         /\ phase' = IF different /\ mutant' \in Values /\ mutant' # original THEN "confirm" ELSE "restore"
    /\ source' = IF phase' = "confirm" THEN "originalCheck" ELSE source
    /\ UNCHANGED <<remaining, paired, leftKilled, rightKilled, suitePassed, original, confirmed, published, leftOutcome, rightOutcome, dropped>>

Confirm ==
    /\ phase = "confirm"
    /\ confirmed' \in BOOLEAN
    /\ phase' = "restore"
    /\ UNCHANGED <<source, remaining, paired, leftKilled, rightKilled, suitePassed, original, mutant, published, leftOutcome, rightOutcome, dropped>>

Restore ==
    /\ phase = "restore"
    /\ \E restored \in BOOLEAN:
         /\ phase' = IF restored THEN "ready" ELSE "blocked"
         /\ source' = IF restored THEN "clean" ELSE source
         /\ published' = (restored /\ suitePassed /\ confirmed)
    /\ UNCHANGED <<remaining, paired, leftKilled, rightKilled, suitePassed, original, mutant, confirmed, leftOutcome, rightOutcome, dropped>>

Recover ==
    /\ phase = "blocked"
    /\ phase' = "ready"
    /\ source' = "clean"
    /\ UNCHANGED <<remaining, paired, leftKilled, rightKilled, suitePassed, original, mutant, confirmed, published, leftOutcome, rightOutcome, dropped>>

Done == phase = "ready" /\ remaining = 0 /\ UNCHANGED vars
Next == Begin \/ Left \/ Right \/ Suite \/ Original \/ Mutant \/ Confirm \/ Restore \/ Recover \/ Done
Spec == Init /\ [][Next]_vars

ReadyIsClean == phase = "ready" => source = "clean"
ComponentsBeforePair == paired /\ phase \in {"suite", "original", "mutant", "confirm"} => leftKilled /\ rightKilled
OriginalSuiteHasNoGeneratedTest == phase \in {"left", "right", "suite"} => source = phase
ReportHasEvidence ==
    published => /\ phase = "ready" /\ suitePassed /\ confirmed
                 /\ original \in Values /\ mutant \in Values /\ original # mutant
                 /\ (paired => leftKilled /\ rightKilled)
\* A candidate leaves every count only because a component alone survives.
DroppedOnlyIfAComponentSurvives ==
    dropped => (leftOutcome \in SurvivesAlone \/ rightOutcome \in SurvivesAlone)
=============================================================================
