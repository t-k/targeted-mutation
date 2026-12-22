--------------------------- MODULE CampaignPhases ---------------------------
(* Ordered reporting is independent of the order in which workers finish.
   A parallel timeout is provisional until the requested serial retry ends.

   Quick tests are given a short limit in the first run (limit_under_mutant in
   src/driver/runner.rs), where a timeout is confirmed anyway: beside other mutants, and
   if timeouts are rechecked. `hasty` is what the last run of a mutant had that makes its
   timeout worth nothing (the short limit, or other mutants beside it). With ShortIsFinal
   a timeout under the short limit counts at once. *)
EXTENDS Naturals, FiniteSets

CONSTANT Baselines, Mutants, WorkerLimits, BaselineLimit, ShortIsFinal
VARIABLES base, jobs, phase, policy, recorded, workers, quick, hasty

finalStates == {"pass", "fail", "timeout", "unconfirmed", "unable"}
activeBaselines == {b \in Baselines : base[b] \in {"tracing", "remeasuring"}}
settings == <<policy, workers, quick>>
vars == <<base, jobs, phase, recorded, hasty, settings>>

Init ==
    /\ base = [b \in Baselines |-> "waiting"]
    /\ jobs = [m \in Mutants |-> "waiting"]
    /\ phase = "baseline"
    /\ policy \in {"serial", "none"}
    /\ recorded = {}
    /\ workers \in WorkerLimits
    /\ quick \in BOOLEAN                 \* the tests are quick
    /\ hasty = [m \in Mutants |-> FALSE]

ShortLimit == quick /\ policy = "serial" /\ workers > 1

BaselineBegin ==
    /\ phase = "baseline"
    /\ \A b \in Baselines : base[b] # "fail"
    /\ Cardinality(activeBaselines) < BaselineLimit
    /\ \E b \in Baselines :
        /\ base[b] = "waiting"
        /\ base' = [base EXCEPT ![b] = "tracing"]
    /\ UNCHANGED <<jobs, phase, recorded, hasty, settings>>

BaselineTraceEnd ==
    /\ phase = "baseline"
    /\ \E b \in Baselines, verdict \in {"pass", "fail", "remeasuring"} :
        /\ base[b] = "tracing"
        /\ base' = [base EXCEPT ![b] = verdict]
    /\ UNCHANGED <<jobs, phase, recorded, hasty, settings>>

BaselineRemeasureEnd ==
    /\ phase = "baseline"
    /\ \E b \in Baselines, verdict \in {"pass", "fail"} :
        /\ base[b] = "remeasuring"
        /\ base' = [base EXCEPT ![b] = verdict]
    /\ UNCHANGED <<jobs, phase, recorded, hasty, settings>>

StartMutants ==
    /\ phase = "baseline"
    /\ (\A b \in Baselines : base[b] = "pass")
        \/ ((\E b \in Baselines : base[b] = "fail")
            /\ activeBaselines = {})
    /\ phase' = IF \A b \in Baselines : base[b] = "pass" THEN "first" ELSE "error"
    /\ UNCHANGED <<base, jobs, recorded, hasty, settings>>

FirstBegin ==
    /\ phase = "first"
    /\ Cardinality({m \in Mutants : jobs[m] = "active"}) < workers
    /\ \E m \in Mutants :
        /\ jobs[m] = "waiting"
        /\ jobs' = [jobs EXCEPT ![m] = "active"]
        /\ hasty' = [hasty EXCEPT ![m] = ShortLimit \/ workers > 1]
    /\ UNCHANGED <<base, phase, recorded, settings>>

FirstEnd ==
    /\ phase = "first"
    /\ \E m \in Mutants, verdict \in {"pass", "fail", "timeout"} :
        /\ jobs[m] = "active"
        /\ LET next == IF verdict # "timeout"
                              \/ workers = 1 \/ (ShortLimit /\ ShortIsFinal) THEN verdict
                       ELSE IF policy = "none" THEN "unconfirmed" ELSE "pending"
           IN /\ jobs' = [jobs EXCEPT ![m] = next]
              /\ recorded' = IF next \in finalStates THEN recorded \cup {m} ELSE recorded
    /\ UNCHANGED <<base, phase, hasty, settings>>

StartRetries ==
    /\ phase = "first"
    /\ \A m \in Mutants : jobs[m] \notin {"waiting", "active"}
    /\ phase' = "recheck"
    /\ UNCHANGED <<base, jobs, recorded, hasty, settings>>

RetryBegin ==
    /\ phase = "recheck"
    /\ \A m \in Mutants : jobs[m] # "active"
    /\ \E m \in Mutants :
        /\ jobs[m] = "pending"
        /\ jobs' = [jobs EXCEPT ![m] = "active"]
        /\ hasty' = [hasty EXCEPT ![m] = FALSE]
    /\ UNCHANGED <<base, phase, recorded, settings>>

RetryEnd ==
    /\ phase = "recheck"
    /\ \E m \in Mutants, result \in finalStates \ {"unconfirmed"} :
        /\ jobs[m] = "active"
        /\ jobs' = [jobs EXCEPT ![m] = result]
        /\ recorded' = recorded \cup {m}
    /\ UNCHANGED <<base, phase, hasty, settings>>

Finish ==
    /\ phase = "recheck"
    /\ recorded = Mutants
    /\ phase' = "done"
    /\ UNCHANGED <<base, jobs, recorded, hasty, settings>>

Stop == phase \in {"done", "error"} /\ UNCHANGED vars

Next == BaselineBegin \/ BaselineTraceEnd \/ BaselineRemeasureEnd \/ StartMutants \/ FirstBegin \/ FirstEnd
        \/ StartRetries \/ RetryBegin \/ RetryEnd \/ Finish \/ Stop
Spec == Init /\ [][Next]_vars /\ WF_vars(Next)

NoPrematureResults == recorded = {m \in Mutants : jobs[m] \in finalStates}
BaselineRequired == phase \in {"first", "recheck", "done"} =>
                      \A b \in Baselines : base[b] = "pass"
BoundedWorkers ==
    /\ Cardinality(activeBaselines) <= BaselineLimit
    /\ Cardinality({m \in Mutants : jobs[m] = "active"}) <=
           IF phase = "recheck" THEN 1 ELSE workers
Policy == policy = "serial" => \A m \in Mutants : jobs[m] # "unconfirmed"
\* A mutant counts as timed out only by a run that was alone and had time enough.
TimeoutNeedsTime == \A m \in Mutants : jobs[m] = "timeout" => ~hasty[m]
Terminates == <>(phase \in {"done", "error"})
=============================================================================
