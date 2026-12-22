---------------------------- MODULE TraceBacklog ----------------------------
(* The runtime does not write a comparison's summary each time a distance that
   is already known comes closer to zero (a loop counting towards its bound does
   that in every round). A thread keeps the latest such summary in its backlog;
   the backlog is written when the thread ends and by a flusher at any time.
   Anything else that is new is written at once by a program that a test starts, which
   may be killed. The test binary itself (`keeps`) puts all its lines in a buffer that
   the flusher writes, and that is written, with every backlog, when the process exits;
   if it is killed its run has failed and the trace is not read.

   One site, distances on one side. `Bug` switches on a wrong variant, to see
   that the properties tell it apart:
     "none"            the protocol as implemented (src/runtime/tmt_rt.rs)
     "no_flush_at_end" a thread ends without writing its backlog
     "keep_first"      the backlog keeps the first summary instead of the latest
     "forget_only"     news of the other kind clears the backlog and is not written
     "no_exit_flush"   the test binary exits without writing its buffer
     "all_keep"        a program that a test starts keeps its lines back too
     "late_kept"       what is added after the exit began still goes to the buffer *)
EXTENDS Naturals, FiniteSets

CONSTANTS Threads, Far, Bug

None == Far + 1
Dist == 1..Far

VARIABLES
    keeps,    \* whether this is the test binary, which keeps lines back (never changes)
    seen,     \* the nearest distance each thread has observed (None: nothing yet)
    kept,     \* what its backlog holds (None: nothing to write)
    pend,     \* a summary on its way to the trace, the tracer's lock not yet taken
    alive,
    buffer,   \* the distances added to the trace and not yet in the file
    written,  \* the distances in the trace file
    process,  \* "runs", "exiting" (the exit handler is done), "exited" or "killed"
    observed  \* ghost: every distance any thread has observed

vars == <<keeps, seen, kept, pend, alive, buffer, written, process, observed>>

Init ==
    /\ keeps \in BOOLEAN
    /\ seen = [t \in Threads |-> None]
    /\ kept = [t \in Threads |-> None]
    /\ pend = [t \in Threads |-> None]
    /\ alive = [t \in Threads |-> TRUE]
    /\ buffer = {}
    /\ written = {}
    /\ process = "runs"
    /\ observed = {}

\* Threads go on while the process exits, until it is gone.
Running == process \in {"runs", "exiting"}

Ready(t) == Running /\ alive[t] /\ pend[t] = None

Buffers ==
    /\ keeps \/ Bug = "all_keep"
    /\ process = "runs" \/ Bug = "late_kept"

\* Adds lines to the trace, under the tracer's lock.
Add(lines) ==
    IF Buffers
      THEN buffer' = buffer \cup lines /\ UNCHANGED written
      ELSE written' = written \cup buffer \cup lines /\ buffer' = {}

\* The first observation, or one that is new in another way (a relation not seen
\* before) and may come with a nearer distance: written at once.
Other(t) ==
    /\ Ready(t)
    /\ \E d \in Dist :
        /\ d <= seen[t]
        /\ seen' = [seen EXCEPT ![t] = d]
        /\ observed' = observed \cup {d}
        /\ kept' = [kept EXCEPT ![t] = None]
        /\ pend' = [pend EXCEPT ![t] = IF Bug = "forget_only" THEN None ELSE d]
    /\ UNCHANGED <<alive, buffer, written, process>>

Write(t) ==
    /\ Running /\ alive[t] /\ pend[t] # None
    /\ Add({pend[t]})
    /\ pend' = [pend EXCEPT ![t] = None]
    /\ UNCHANGED <<seen, kept, alive, process, observed>>

\* A known distance comes closer: kept for later.
Closer(t) ==
    /\ Ready(t)
    /\ seen[t] # None
    /\ \E d \in Dist :
        /\ d < seen[t]
        /\ seen' = [seen EXCEPT ![t] = d]
        /\ observed' = observed \cup {d}
        /\ kept' = [kept EXCEPT ![t] =
                      IF Bug = "keep_first" /\ kept[t] # None THEN kept[t] ELSE d]
    /\ UNCHANGED <<pend, alive, buffer, written, process>>

\* The flusher, or the end of another thread, writes one backlog.
Drain(t) ==
    /\ Running /\ kept[t] # None
    /\ Add({kept[t]})
    /\ kept' = [kept EXCEPT ![t] = None]
    /\ UNCHANGED <<seen, pend, alive, process, observed>>

\* The flusher writes the buffer.
Flush ==
    /\ Running /\ buffer # {}
    /\ written' = written \cup buffer
    /\ buffer' = {}
    /\ UNCHANGED <<seen, kept, pend, alive, process, observed>>

KeptByAny == {kept[t] : t \in Threads} \ {None}

\* The process begins to exit, whatever its threads do. The test binary's handler writes
\* what is kept back; another program has no handler.
BeginExit ==
    /\ process = "runs"
    /\ process' = "exiting"
    /\ IF keeps /\ Bug # "no_exit_flush"
         THEN /\ written' = written \cup buffer \cup KeptByAny
              /\ buffer' = {}
              /\ kept' = [t \in Threads |-> None]
         ELSE UNCHANGED <<written, buffer, kept>>
    /\ UNCHANGED <<seen, pend, alive, observed>>

Gone ==
    /\ \/ process = "exiting" /\ process' = "exited"
       \/ process = "runs" /\ process' = "killed"
    /\ UNCHANGED <<seen, kept, pend, alive, buffer, written, observed>>

End(t) ==
    /\ Ready(t)
    /\ alive' = [alive EXCEPT ![t] = FALSE]
    /\ IF Bug = "no_flush_at_end" \/ kept[t] = None
         THEN UNCHANGED <<buffer, written, kept>>
         ELSE /\ Add({kept[t]})
              /\ kept' = [kept EXCEPT ![t] = None]
    /\ UNCHANGED <<seen, pend, process, observed>>

Next ==
    /\ \/ \E t \in Threads : Other(t) \/ Write(t) \/ Closer(t) \/ Drain(t) \/ End(t)
       \/ Flush \/ BeginExit \/ Gone
    /\ UNCHANGED keeps

Spec == Init /\ [][Next]_vars

Min(S) == CHOOSE m \in S : \A x \in S : m <= x

TypeOK ==
    /\ seen \in [Threads -> Dist \cup {None}]
    /\ kept \in [Threads -> Dist \cup {None}]
    /\ pend \in [Threads -> Dist \cup {None}]
    /\ buffer \subseteq Dist
    /\ written \subseteq Dist
    /\ process \in {"runs", "exiting", "exited", "killed"}

Added == written \cup buffer

\* The trace never says more than was observed.
NothingInvented == Added \subseteq observed

\* What a thread knows is in the trace, in its backlog or on its way.
NothingLost ==
    \A t \in Threads :
        seen[t] # None => seen[t] \in Added \cup {kept[t], pend[t]}

\* A backlog only holds a distance nearer than one the trace already has: what a backlog
\* loses at the exit leaves the site in the trace, further from zero than it was observed
\* (`tests/runtime_process.rs` shows it on a process).
OnlyNearerIsKept ==
    \A t \in Threads :
        kept[t] # None => \E d \in Added : d > kept[t]

\* A trace that is read: the test binary's if it was not killed, a program's in any case.
Read == process = "exited" \/ (process = "killed" /\ ~keeps)

\* All that the end of a process can take from a trace that is read: of each thread, a
\* nearer distance its backlog keeps, or the one observation it is writing at that moment
\* (`pend`, the tracer's lock not yet taken). That one may be the thread's first
\* observation, and then nothing of it is in the trace.
EndLosesLittle ==
    Read =>
        \A t \in Threads :
            (seen[t] # None /\ seen[t] \notin written) =>
                \/ pend[t] = seen[t]
                \/ /\ kept[t] = seen[t]
                   /\ \E d \in written : d > seen[t]

\* When every thread had ended before the process did, the trace has the nearest distance.
CompleteAtTheEnd ==
    Read /\ (\A t \in Threads : ~alive[t]) /\ observed # {} =>
        written # {} /\ Min(written) = Min(observed)
=============================================================================
