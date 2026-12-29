------------------------- MODULE SourceCompletion -------------------------
EXTENDS Naturals
CONSTANTS N, Ordered, DropQueue, StopAtGap, LoseInterrupted
Candidates == 1..N
VARIABLES completed, queued, saved, pending, phase, resumed, reported, missing, deferred, retried, unconfirmed
vars == <<completed, queued, saved, pending, phase, resumed, reported, missing, deferred, retried, unconfirmed>>

Init ==
    /\ completed = {} /\ queued = {} /\ saved = {} /\ pending = {}
    /\ phase = "work" /\ resumed = FALSE
    /\ reported = {} /\ missing = {}
    /\ deferred = {} /\ retried = {} /\ unconfirmed = {}

\* Workers send final results in arbitrary order. A timeout or external
\* kill remains pending until a serial retry after all workers finish.
Complete(i) ==
    /\ phase = "work" /\ i \notin (completed \cup pending)
    /\ completed' = completed \cup {i} /\ queued' = queued \cup {i}
    /\ pending' = pending \ {i}
    /\ UNCHANGED <<saved, phase, resumed, reported, missing, deferred, retried, unconfirmed>>

Defer(i) ==
    /\ phase = "work" /\ i \notin (completed \cup pending)
    /\ pending' = pending \cup {i} /\ deferred' = deferred \cup {i}
    /\ UNCHANGED <<completed, queued, saved, phase, resumed, reported, missing, retried, unconfirmed>>

Receive(i) ==
    /\ phase \in {"work", "drain"} /\ i \in queued
    /\ queued' = queued \ {i}
    /\ LET received == completed \ queued' IN
        saved' = IF Ordered THEN {j \in received : 1..j \subseteq received}
                 ELSE saved \cup {i}
    /\ UNCHANGED <<completed, pending, phase, resumed, reported, missing, deferred, retried, unconfirmed>>

\* Interruption or a worker stopping early closes the senders. Results
\* already sent are still delivered before the catalogue is consumed.
Stop ==
    /\ phase = "work" /\ (~resumed \/ completed \cup pending = Candidates)
    /\ phase' = "drain"
    /\ UNCHANGED <<completed, queued, saved, pending, resumed, reported, missing, deferred, retried, unconfirmed>>

Drained ==
    /\ phase = "drain" /\ (queued = {} \/ DropQueue)
    /\ phase' = IF completed \cup pending = Candidates THEN "serial" ELSE "interrupted"
    /\ UNCHANGED <<completed, queued, saved, pending, resumed, reported, missing, deferred, retried, unconfirmed>>

\* No worker remains. Commit each serial result before starting the next.
Retry ==
    /\ phase = "serial" /\ pending # {}
    /\ LET i == CHOOSE j \in pending : \A k \in pending : j <= k IN
        /\ completed' = completed \cup {i} /\ saved' = saved \cup {i}
        /\ pending' = pending \ {i} /\ retried' = retried \cup {i}
    /\ UNCHANGED <<queued, phase, resumed, reported, missing, deferred, unconfirmed>>

InterruptRetry ==
    /\ phase = "serial" /\ pending # {} /\ ~resumed
    /\ phase' = "interrupted"
    /\ UNCHANGED <<completed, queued, saved, pending, resumed, reported, missing, deferred, retried, unconfirmed>>

FinishRetries ==
    /\ phase = "interrupted" \/ (phase = "serial" /\ pending = {})
    /\ phase' = "report"
    /\ unconfirmed' = IF LoseInterrupted /\ retried # {} THEN {} ELSE pending
    /\ UNCHANGED <<completed, queued, saved, pending, resumed, reported, missing, deferred, retried>>

ReportNext ==
    /\ phase = "report"
    /\ LET todo == Candidates \ (reported \cup missing) IN
        IF todo = {} THEN
            /\ phase' = "done" /\ UNCHANGED <<reported, missing>>
        ELSE LET i == CHOOSE j \in todo : \A k \in todo : j <= k IN
            /\ reported' = IF i \in saved THEN reported \cup {i} ELSE reported
            /\ missing' = IF i \in saved THEN missing ELSE missing \cup {i}
            /\ phase' = IF StopAtGap /\ i \notin saved THEN "done" ELSE phase
    /\ UNCHANGED <<completed, queued, saved, pending, resumed, deferred, retried, unconfirmed>>

Resume ==
    /\ phase = "done" /\ ~resumed /\ resumed' = TRUE /\ phase' = "work"
    /\ completed' = saved /\ queued' = {} /\ pending' = {}
    /\ reported' = {} /\ missing' = {}
    /\ deferred' = {} /\ retried' = {} /\ unconfirmed' = {}
    /\ UNCHANGED saved

Next == (\E i \in Candidates : Complete(i) \/ Defer(i) \/ Receive(i))
        \/ Stop \/ Drained \/ Retry \/ InterruptRetry \/ FinishRetries \/ ReportNext \/ Resume
        \/ (phase = "done" /\ resumed /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars
DurableAtStop == phase \in {"report", "done"} => saved = completed
RetriesAccounted == phase \in {"report", "done"} =>
    /\ deferred = retried \cup unconfirmed /\ retried \cap unconfirmed = {}
    /\ retried \subseteq saved /\ unconfirmed \cap saved = {}
OnlyFinal == saved \subseteq completed /\ saved \cap pending = {}
CatalogueOrder == \A j \in reported \cup missing : 1..j \subseteq (reported \cup missing)
ReportedPastGaps == phase = "done" => reported = completed
AllAccounted == phase = "done" => missing = Candidates \ completed
=============================================================================
