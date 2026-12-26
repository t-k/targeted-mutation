--------------------------- MODULE CampaignPhases ---------------------------
(* Ordered reporting is independent of the order in which workers finish.
   A parallel timeout is provisional until the requested retry ends.

   Tests are given a short limit in the first run (limit_under_mutant in
   src/driver/runner.rs), where a timeout is confirmed anyway: beside other mutants, and
   if timeouts are rechecked. `hasty` is what the last run of a mutant had that makes its
   timeout worth nothing (the short limit, or other mutants beside it). With ShortIsFinal
   a timeout under the short limit counts at once.

   Retries (recheck_timeouts in src/driver/session.rs) have the whole limit. The mutants
   that seemed to compute for ever in their first run (`spent`) are run again up to PairLimit at a time
   where the campaign has RoomForPairs workers. A timeout there counts if the mutant computed
   all the time; any other is settled by a run alone. With PairIsFinal every timeout of a
   pair counts.

   What a first run is asked for (computed_all_along in src/driver/runner.rs) is less than
   what a pair is: the mutants of a first run share the processors, so the time a thread
   waited for one counts too, or less time is enough. No verdict rests on it. Here any mutant
   may seem to compute for ever when its first run is stopped, so that the rule can be any.
   With FirstRuleInPairs a pair is asked for no more than a first run.

   A mutant that is `hungry` holds much memory when its first run is stopped, and is run
   again alone. With PairsHungry it can be run beside another.

   To compute all the time is said of one thread: the busiest one of the test program
   computed for the whole limit (max_thread_cpu_time in src/driver/cpu_time.rs), so
   it waited for next to nothing. With SumsThreads it is said of the time of all threads
   together. Two that compute for half of the limit and then wait for what the other mutant
   holds have that sum as well, so a mutant that only waits can seem to compute.

   `kind` is what a mutant does: it ends, unless it is starved of a processor or waits for
   what another mutant holds; it is slow and ends within the whole limit only; it waits for
   ever (asleep); or it computes for ever (endless). A finiteCpu mutant needs 95 units of CPU for a limit of 100.
   Beside another it can receive 90 to 94 before the deadline. *)
EXTENDS Naturals, FiniteSets

CONSTANT Baselines, Mutants, WorkerLimits, BaselineLimit, RoomForPairs, ShortIsFinal, PairIsFinal,
         OldCpuRule, SumsThreads, FirstRuleInPairs, PairsHungry
VARIABLES base, jobs, phase, policy, recorded, workers, shorter, hasty, spent, kind, hungry

finalStates == {"pass", "fail", "timeout", "unconfirmed", "unable"}
activeBaselines == {b \in Baselines : base[b] \in {"tracing", "remeasuring"}}
active == {m \in Mutants : jobs[m] = "active"}
settings == <<policy, workers, shorter, kind>>
vars == <<base, jobs, phase, recorded, hasty, spent, hungry, settings>>

Init ==
    /\ base = [b \in Baselines |-> "waiting"]
    /\ jobs = [m \in Mutants |-> "waiting"]
    /\ phase = "baseline"
    /\ policy \in {"serial", "none"}
    /\ recorded = {}
    /\ workers \in WorkerLimits
    /\ shorter \in BOOLEAN                 \* the runner permits a provisional limit
    /\ hasty = [m \in Mutants |-> FALSE]
    /\ spent = [m \in Mutants |-> FALSE]
    /\ kind \in [Mutants -> {"ends", "slow", "finiteCpu", "asleep", "endless"}]
    /\ hungry = [m \in Mutants |-> FALSE]

ShortLimit == shorter /\ policy = "serial" /\ workers > 1
\* Negative configurations keep the original two-way limit. The main configuration
\* overrides this constant operator to model a machine with eight available cores.
PairLimit == 2
RetryLimit == IF workers < RoomForPairs THEN 1
              ELSE IF workers \div 2 < PairLimit THEN workers \div 2 ELSE PairLimit

\* How a run of m can come to its limit, by whether it is found to have computed all the time
\* (none: it ends before), and what else it can come to.
Timeouts(m, short, beside) ==
    CASE kind[m] = "endless" -> {TRUE, FALSE}
      [] kind[m] = "asleep" -> {FALSE}
      [] kind[m] = "slow" /\ short -> {TRUE, FALSE}
      [] kind[m] = "finiteCpu" /\ beside /\ OldCpuRule -> {TRUE, FALSE}
      [] OTHER -> IF ~beside THEN {} ELSE IF SumsThreads THEN {TRUE, FALSE} ELSE {FALSE}
\* The same of a first run, by whether the mutant seems to compute for ever.
FirstTimeouts(m) == IF Timeouts(m, ShortLimit, workers > 1) = {} THEN {} ELSE {TRUE, FALSE}
PairTimeouts(m) == IF FirstRuleInPairs THEN {TRUE, FALSE} ELSE Timeouts(m, FALSE, TRUE)
Ends(m) == IF kind[m] \in {"ends", "slow", "finiteCpu"} THEN {"pass", "fail"} ELSE {}

BaselineBegin ==
    /\ phase = "baseline"
    /\ \A b \in Baselines : base[b] # "fail"
    /\ Cardinality(activeBaselines) < BaselineLimit
    /\ \E b \in Baselines :
        /\ base[b] = "waiting"
        /\ base' = [base EXCEPT ![b] = "tracing"]
    /\ UNCHANGED <<jobs, phase, recorded, hasty, spent, hungry, settings>>

BaselineTraceEnd ==
    /\ phase = "baseline"
    /\ \E b \in Baselines, verdict \in {"pass", "fail", "remeasuring"} :
        /\ base[b] = "tracing"
        /\ base' = [base EXCEPT ![b] = verdict]
    /\ UNCHANGED <<jobs, phase, recorded, hasty, spent, hungry, settings>>

BaselineRemeasureEnd ==
    /\ phase = "baseline"
    /\ \E b \in Baselines, verdict \in {"pass", "fail"} :
        /\ base[b] = "remeasuring"
        /\ base' = [base EXCEPT ![b] = verdict]
    /\ UNCHANGED <<jobs, phase, recorded, hasty, spent, hungry, settings>>

StartMutants ==
    /\ phase = "baseline"
    /\ (\A b \in Baselines : base[b] = "pass")
        \/ ((\E b \in Baselines : base[b] = "fail")
            /\ activeBaselines = {})
    /\ phase' = IF \A b \in Baselines : base[b] = "pass" THEN "first" ELSE "error"
    /\ UNCHANGED <<base, jobs, recorded, hasty, spent, hungry, settings>>

FirstBegin ==
    /\ phase = "first"
    /\ Cardinality(active) < workers
    /\ \E m \in Mutants :
        /\ jobs[m] = "waiting"
        /\ jobs' = [jobs EXCEPT ![m] = "active"]
        /\ hasty' = [hasty EXCEPT ![m] = ShortLimit \/ workers > 1]
    /\ UNCHANGED <<base, phase, recorded, spent, hungry, settings>>

FirstEnd ==
    /\ phase = "first"
    /\ \E m \in active :
        \/ \E verdict \in Ends(m) :
            /\ jobs' = [jobs EXCEPT ![m] = verdict]
            /\ recorded' = recorded \cup {m}
            /\ UNCHANGED <<spent, hungry>>
        \/ \E computed \in FirstTimeouts(m), much \in BOOLEAN :
            LET next == IF workers = 1 \/ (ShortLimit /\ ShortIsFinal) THEN "timeout"
                        ELSE IF policy = "none" THEN "unconfirmed" ELSE "pending"
            IN /\ jobs' = [jobs EXCEPT ![m] = next]
               /\ recorded' = IF next \in finalStates THEN recorded \cup {m} ELSE recorded
               /\ hungry' = [hungry EXCEPT ![m] = much]
               /\ spent' = [spent EXCEPT ![m] = computed /\ (~much \/ PairsHungry)]
    /\ UNCHANGED <<base, phase, hasty, settings>>

\* Those that are run again beside another.
paired == {m \in Mutants : jobs[m] = "pending" /\ spent[m]}

StartRetries ==
    /\ phase = "first"
    /\ \A m \in Mutants : jobs[m] \notin {"waiting", "active"}
    /\ phase' = IF RetryLimit > 1 /\ Cardinality(paired) > 1 THEN "pairs" ELSE "recheck"
    /\ UNCHANGED <<base, jobs, recorded, hasty, spent, hungry, settings>>

PairBegin ==
    /\ phase = "pairs"
    /\ Cardinality(active) < RetryLimit
    /\ \E m \in paired :
        /\ jobs' = [jobs EXCEPT ![m] = "active"]
        /\ hasty' = [hasty EXCEPT ![m] = TRUE]
    /\ UNCHANGED <<base, phase, recorded, spent, hungry, settings>>

PairEnd ==
    /\ phase = "pairs"
    /\ \E m \in active :
        \/ \E verdict \in Ends(m) \cup {"unable"} :
            /\ jobs' = [jobs EXCEPT ![m] = verdict]
            /\ recorded' = recorded \cup {m}
            /\ UNCHANGED <<spent, hasty>>
        \/ \E computed \in PairTimeouts(m) :
            LET counts == computed \/ PairIsFinal
            IN /\ jobs' = [jobs EXCEPT ![m] = IF counts THEN "timeout" ELSE "pending"]
               /\ recorded' = IF counts THEN recorded \cup {m} ELSE recorded
               /\ spent' = [spent EXCEPT ![m] = computed]
               /\ hasty' = [hasty EXCEPT ![m] = ~computed]
    /\ UNCHANGED <<base, phase, hungry, settings>>

PairsEnd ==
    /\ phase = "pairs"
    /\ paired = {} /\ active = {}
    /\ phase' = "recheck"
    /\ UNCHANGED <<base, jobs, recorded, hasty, spent, hungry, settings>>

RetryBegin ==
    /\ phase = "recheck"
    /\ active = {}
    /\ \E m \in Mutants :
        /\ jobs[m] = "pending"
        /\ jobs' = [jobs EXCEPT ![m] = "active"]
        /\ hasty' = [hasty EXCEPT ![m] = FALSE]
    /\ UNCHANGED <<base, phase, recorded, spent, hungry, settings>>

RetryEnd ==
    /\ phase = "recheck"
    /\ \E m \in active :
        \E result \in Ends(m) \cup {"unable"}
                       \cup (IF Timeouts(m, FALSE, FALSE) # {} THEN {"timeout"} ELSE {}) :
            /\ jobs' = [jobs EXCEPT ![m] = result]
            /\ recorded' = recorded \cup {m}
    /\ UNCHANGED <<base, phase, hasty, spent, hungry, settings>>

Finish ==
    /\ phase = "recheck"
    /\ recorded = Mutants
    /\ phase' = "done"
    /\ UNCHANGED <<base, jobs, recorded, hasty, spent, hungry, settings>>

Stop == phase \in {"done", "error"} /\ UNCHANGED vars

Next == BaselineBegin \/ BaselineTraceEnd \/ BaselineRemeasureEnd \/ StartMutants \/ FirstBegin \/ FirstEnd
        \/ StartRetries \/ PairBegin \/ PairEnd \/ PairsEnd \/ RetryBegin \/ RetryEnd \/ Finish \/ Stop
Spec == Init /\ [][Next]_vars /\ WF_vars(Next)

NoPrematureResults == recorded = {m \in Mutants : jobs[m] \in finalStates}
BaselineRequired == phase \in {"first", "pairs", "recheck", "done"} =>
                      \A b \in Baselines : base[b] = "pass"
BoundedWorkers ==
    /\ Cardinality(activeBaselines) <= BaselineLimit
    /\ Cardinality(active) <= CASE phase = "recheck" -> 1
                                [] phase = "pairs" -> RetryLimit
                                [] OTHER -> workers
    /\ phase = "pairs" => workers >= RoomForPairs /\ 2 * Cardinality(active) <= workers /\ Cardinality(active) <= PairLimit
Policy == policy = "serial" => \A m \in Mutants : jobs[m] # "unconfirmed"
\* A mutant counts as timed out only by a run that had time enough: it was alone, or it
\* computed for the whole limit beside one other.
TimeoutNeedsTime == \A m \in Mutants : jobs[m] = "timeout" => ~hasty[m]
\* Whatever it was run beside, only a mutant that does not end is found to time out.
NoFalseTimeout == \A m \in Mutants : jobs[m] = "timeout" => kind[m] \in {"asleep", "endless"}
\* No mutant that is known to hold much memory is run again beside another.
MemoryForOne == phase = "pairs" => \A m \in active : ~hungry[m]
Terminates == <>(phase \in {"done", "error"})
=============================================================================
