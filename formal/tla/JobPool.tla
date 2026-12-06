------------------------------ MODULE JobPool ------------------------------
(* The parallel mutant runner (runner::pool_until in src/driver/runner.rs, which
   run_pool_partial and Session::run_jobs both use).

   Workers share one counter and one stop flag. A worker looks at the flag at the
   top of its loop (Check); if it is clear, it claims the next job by reading and
   advancing the counter in one atomic step (fetch_add), runs the job, and stores
   the result in the slot of that job. A worker stops when the flag is set or the
   counter is past the last job. The flag can be set between a worker's look at
   it and its claim: that worker still begins the job it claims.

   A job can fail, by an error or by a panic. With CatchPanics (the code since
   0.26: catch_unwind turns a panic into the job's error) a failure sets the flag
   and the worker goes back to the top of its loop. Without it (the code before),
   an error set the flag but a panic ended the worker's thread and left the flag
   clear, so the other workers ran every remaining job before the panic was seen.

   Checked: no job runs twice; a result is only ever written by the worker that
   claimed the job; when every worker has stopped and no job failed, every job
   has a result; after the first failure at most |Workers| - 1 jobs begin (those
   of the workers that had already looked at the flag); every worker stops. *)
EXTENDS Naturals, FiniteSets

CONSTANTS Workers, NumJobs, CatchPanics

VARIABLES next, claimed, result, pc, stop, failed, begunAfterFailure
vars == <<next, claimed, result, pc, stop, failed, begunAfterFailure>>

Jobs == 1..NumJobs

Init ==
    /\ next = 1
    /\ claimed = [w \in Workers |-> 0]
    /\ result = [j \in Jobs |-> 0]        \* 0: no result yet, otherwise the number of runs
    /\ pc = [w \in Workers |-> "idle"]
    /\ stop = FALSE
    /\ failed = FALSE                     \* some job has failed (history)
    /\ begunAfterFailure = 0              \* jobs claimed after the first failure (history)

\* The top of the loop: `while !stop`.
Check(w) ==
    /\ pc[w] = "idle"
    /\ pc' = [pc EXCEPT ![w] = IF stop THEN "done" ELSE "checked"]
    /\ UNCHANGED <<next, claimed, result, stop, failed, begunAfterFailure>>

Claim(w) ==
    /\ pc[w] = "checked"
    /\ next <= NumJobs
    /\ claimed' = [claimed EXCEPT ![w] = next]
    /\ next' = next + 1
    /\ pc' = [pc EXCEPT ![w] = "running"]
    /\ begunAfterFailure' = IF failed THEN begunAfterFailure + 1 ELSE begunAfterFailure
    /\ UNCHANGED <<result, stop, failed>>

Exhausted(w) ==
    /\ pc[w] = "checked"
    /\ next > NumJobs
    /\ pc' = [pc EXCEPT ![w] = "done"]
    /\ UNCHANGED <<next, claimed, result, stop, failed, begunAfterFailure>>

Finish(w) ==
    /\ pc[w] = "running"
    /\ result' = [result EXCEPT ![claimed[w]] = @ + 1]
    /\ pc' = [pc EXCEPT ![w] = "idle"]
    /\ UNCHANGED <<next, claimed, stop, failed, begunAfterFailure>>

\* The job returned an error: its result is the error, and the flag is set.
Fail(w) ==
    /\ pc[w] = "running"
    /\ result' = [result EXCEPT ![claimed[w]] = @ + 1]
    /\ stop' = TRUE
    /\ failed' = TRUE
    /\ pc' = [pc EXCEPT ![w] = "idle"]
    /\ UNCHANGED <<next, claimed, begunAfterFailure>>

\* The job panicked.
Panic(w) ==
    /\ pc[w] = "running"
    /\ failed' = TRUE
    /\ IF CatchPanics
         THEN /\ result' = [result EXCEPT ![claimed[w]] = @ + 1]
              /\ stop' = TRUE
              /\ pc' = [pc EXCEPT ![w] = "idle"]
         ELSE /\ pc' = [pc EXCEPT ![w] = "dead"]
              /\ UNCHANGED <<result, stop>>
    /\ UNCHANGED <<next, claimed, begunAfterFailure>>

Next == \E w \in Workers :
    Check(w) \/ Claim(w) \/ Exhausted(w) \/ Finish(w) \/ Fail(w) \/ Panic(w)

Spec == Init /\ [][Next]_vars /\ WF_vars(Next)

Stopped(w) == pc[w] \in {"done", "dead"}

NoJobRunsTwice == \A j \in Jobs : result[j] <= 1
DistinctClaims ==
    \A v, w \in Workers :
        (v # w /\ pc[v] = "running" /\ pc[w] = "running") => claimed[v] # claimed[w]
AllDoneMeansComplete ==
    ((\A w \in Workers : Stopped(w)) /\ ~failed) => \A j \in Jobs : result[j] = 1
FailureStopsNewJobs == begunAfterFailure <= Cardinality(Workers) - 1
Terminates == <>(\A w \in Workers : Stopped(w))
=============================================================================
