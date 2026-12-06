---------------------------- MODULE BoundedWait ----------------------------
\* tests/common/mod.rs wait_within: poll the child until it exits or the limit
\* passes; at the limit, SIGTERM, a grace period, SIGKILL, reap, panic. After an
\* exit in time, wait for the pipes to close until the same deadline.
EXTENDS Naturals

CONSTANTS Limit, Grace

VARIABLES t, child, ignoresTerm, leftover, pc, termAt, seen

vars == <<t, child, ignoresTerm, leftover, pc, termAt, seen>>
Max == Limit + Grace + 1
Done == pc \in {"returned", "panicked"}

Init ==
  /\ t = 0
  /\ child = "running"
  /\ ignoresTerm \in BOOLEAN
  /\ leftover \in BOOLEAN       \* a process it left holds stdout or stderr open
  /\ pc = "poll"
  /\ termAt = 0
  /\ seen = FALSE               \* the helper has seen the leftover process (ps)

\* The environment: time passes, the child may exit on its own, a leftover
\* process may close the pipe. None of these is assumed to happen.
ChildExits == child = "running" /\ child' = "exited" /\ UNCHANGED <<t, ignoresTerm, leftover, pc, termAt, seen>>
LeftoverEnds == leftover /\ leftover' = FALSE /\ UNCHANGED <<t, child, ignoresTerm, pc, termAt, seen>>

\* The helper looks at the process table now and then while the child runs; the
\* leftover may also leave before any look (then it is never seen).
Look == pc = "poll" /\ child = "running" /\ leftover /\ ~seen /\ seen' = TRUE
        /\ UNCHANGED <<t, child, ignoresTerm, leftover, pc, termAt>>

Poll ==
  /\ pc = "poll"
  /\ \/ child = "exited" /\ child' = "reaped" /\ pc' = "drain" /\ UNCHANGED termAt
     \/ child = "running" /\ t >= Limit /\ pc' = "grace" /\ termAt' = t
        /\ child' = IF ignoresTerm THEN "running" ELSE "exited"
  /\ UNCHANGED <<t, ignoresTerm, leftover, seen>>

GraceWait ==
  /\ pc = "grace"
  /\ \/ child = "exited" /\ child' = "reaped"
     \/ child = "running" /\ t >= termAt + Grace /\ child' = "reaped"   \* SIGKILL, then wait
  /\ pc' = "panicked"
  /\ leftover' = (leftover /\ ~seen)                                \* kill what was seen
  /\ UNCHANGED <<t, ignoresTerm, termAt, seen>>

Drain ==
  /\ pc = "drain"
  /\ \/ ~leftover /\ pc' = "returned" /\ UNCHANGED leftover
     \/ leftover /\ t >= Limit /\ pc' = "panicked" /\ leftover' = ~seen
  /\ UNCHANGED <<t, child, ignoresTerm, termAt, seen>>

Helper == Poll \/ GraceWait \/ Drain

\* The helper polls every 20 ms: in a unit of time it takes any step it can.
Tick == t < Max /\ ~ENABLED Helper /\ t' = t + 1
        /\ UNCHANGED <<child, ignoresTerm, leftover, pc, termAt, seen>>
Next == Helper \/ Look \/ Tick \/ ChildExits \/ LeftoverEnds \/ (Done /\ UNCHANGED vars)

\* Time passes and the helper acts when it can; the child and the leftover
\* process get no fairness at all.
Spec == Init /\ [][Next]_vars /\ WF_vars(Helper) /\ WF_vars(Tick)

TypeOK ==
  /\ t \in 0..Max
  /\ child \in {"running", "exited", "reaped"}
  /\ pc \in {"poll", "grace", "drain", "returned", "panicked"}

\* The helper never gives up on a child it has not reaped: no zombie, no
\* process left running by the test.
ReapedWhenDone == Done => child = "reaped"
\* A returned Output is the whole output: nothing still holds the pipes.
ReturnedOutputIsComplete == pc = "returned" => ~leftover
\* A leftover process the helper saw does not outlive a failed wait.
KilledWhenSeen == (pc = "panicked" /\ seen) => ~leftover
\* A panic means the limit passed.
PanicOnlyPastLimit == pc = "panicked" => t >= Limit

Terminates == <>Done
=============================================================================
