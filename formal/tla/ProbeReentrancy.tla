-------------------------- MODULE ProbeReentrancy --------------------------
(* A probe can be entered while the runtime is at work on the same thread: the
   runtime allocates (while it reads its settings, while a thread-local table
   is borrowed and grows, while the tracer's lock is held), and the allocator
   of the crate under test (`#[global_allocator]`) may itself run instrumented
   code. Without a guard such a probe starts the initialisation it is inside
   of, borrows the table that is borrowed, or takes the lock its own thread
   holds: the process stops for ever (or panics inside the allocator).

   The runtime (src/runtime/tmt_rt.rs) marks the thread as "inside" for as
   long as it is at work, and a probe that finds the mark does what the code
   it stands for does: no record, no mutant. The mark is a thread-local flag
   that every piece of runtime work saves, sets and restores, so nested work
   keeps it.

   Each thread has a stack of frames:
     "user"   code of the crate under test
     "alloc"  its allocator, called by the frame below
     "probe"  a probe that has not decided yet what to do
     "init"   the one-time initialisation (owns the once-cell)
     "rec"    recording with the thread's table borrowed (`SEEN_CMP` and the
              other seen-tables in `record_cmp`, `record_cast_busy`,
              `bits_are_news_u16`)
     "write"  recording after the borrow ended: what is news goes out
     "keep"   holding the thread's own backlog (`Backlog::keep` / `forget`)
     "lock"   holding the tracer's lock (`with_tracer`)
   The order is the one of `record_cmp`: the table is borrowed and let go of
   before a backlog or the tracer is locked, so a lock is never taken with
   the table borrowed. Every frame of runtime work remembers the mark it
   found.

   `Guard = FALSE` is the runtime without the mark: TLC then finds each of the
   ways to stop (`fault`: "once", "borrow", "backlog", "lock") and a
   re-entrant probe that records. Checked by hand with a module that extends
   this one, `Guard = FALSE`, and one of the invariants `NoOnceFault`,
   `NoBorrowFault`, `NoBacklogFault`, `NoLockFault` (each is violated); with
   `Guard = TRUE` all four hold. *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS Threads, MaxDepth, Guard

Work == {"init", "rec", "write", "keep", "lock"}

VARIABLES
    stack,     \* per thread: sequence of [kind, saved]
    inside,    \* per thread: the mark
    once,      \* "none", "running", "done"
    owner,     \* the thread that runs the initialisation
    borrowed,  \* per thread: its table is mutably borrowed
    keeping,   \* the threads holding their own backlog's lock
    holder,    \* the threads holding the tracer's lock (at most one)
    fault,     \* "none", or how a thread stopped itself
    acted      \* ghost: a probe recorded or mutated while its thread was at runtime work

vars == <<stack, inside, once, owner, borrowed, keeping, holder, fault, acted>>

Frame(kind, saved) == [kind |-> kind, saved |-> saved]

Top(t) == stack[t][Len(stack[t])]
Pop(s) == SubSeq(s, 1, Len(s) - 1)
Push(t, kind) == stack' = [stack EXCEPT ![t] = Append(@, Frame(kind, inside[t]))]

\* Runtime work is somewhere below the top of the stack.
AtWork(t) == \E i \in 1..Len(stack[t]) : stack[t][i].kind \in Work

Init ==
    /\ stack = [t \in Threads |-> <<Frame("user", FALSE)>>]
    /\ inside = [t \in Threads |-> FALSE]
    /\ once = "none"
    /\ owner \in Threads
    /\ borrowed = [t \in Threads |-> FALSE]
    /\ keeping = {}
    /\ holder = {}
    /\ fault = "none"
    /\ acted = FALSE

Running(t) == fault = "none" /\ Len(stack[t]) < MaxDepth

\* User code, or the allocator, reaches an instrumented site.
EnterProbe(t) ==
    /\ Running(t)
    /\ Top(t).kind \in {"user", "alloc"}
    /\ Push(t, "probe")
    /\ UNCHANGED <<inside, once, owner, borrowed, keeping, holder, fault, acted>>

\* Runtime work allocates: the allocator of the crate runs on this thread.
Allocate(t) ==
    /\ Running(t)
    /\ Top(t).kind \in Work
    /\ Push(t, "alloc")
    /\ UNCHANGED <<inside, once, owner, borrowed, keeping, holder, fault, acted>>

Return(t) ==
    /\ fault = "none"
    /\ Top(t).kind = "alloc"
    /\ stack' = [stack EXCEPT ![t] = Pop(@)]
    /\ UNCHANGED <<inside, once, owner, borrowed, keeping, holder, fault, acted>>

\* The probe finds the mark: it does what the code it stands for does.
StandAside(t) ==
    /\ fault = "none"
    /\ Top(t).kind = "probe"
    /\ Guard /\ inside[t]
    /\ stack' = [stack EXCEPT ![t] = Pop(@)]
    /\ UNCHANGED <<inside, once, owner, borrowed, keeping, holder, fault, acted>>

Unmarked(t) == Top(t).kind = "probe" /\ ~(Guard /\ inside[t])

\* The first probe of the process reads the settings.
StartInit(t) ==
    /\ Running(t)
    /\ Unmarked(t)
    /\ once = "none"
    /\ once' = "running"
    /\ owner' = t
    /\ Push(t, "init")
    /\ inside' = [inside EXCEPT ![t] = TRUE]
    /\ UNCHANGED <<borrowed, keeping, holder, fault, acted>>

\* A probe asks for the settings its own thread is still reading.
InitAgain(t) ==
    /\ fault = "none"
    /\ Unmarked(t)
    /\ once = "running" /\ owner = t
    /\ fault' = "once"
    /\ UNCHANGED <<stack, inside, once, owner, borrowed, keeping, holder, acted>>

FinishInit(t) ==
    /\ fault = "none"
    /\ Top(t).kind = "init"
    /\ once' = "done"
    /\ inside' = [inside EXCEPT ![t] = Top(t).saved]
    /\ stack' = [stack EXCEPT ![t] = Pop(@)]
    /\ UNCHANGED <<owner, borrowed, keeping, holder, fault, acted>>

\* The probe applies the mutant: nothing of the runtime is held for that.
Mutate(t) ==
    /\ fault = "none"
    /\ Unmarked(t)
    /\ once = "done"
    /\ acted' = (acted \/ AtWork(t))
    /\ stack' = [stack EXCEPT ![t] = Pop(@)]
    /\ UNCHANGED <<inside, once, owner, borrowed, keeping, holder, fault>>

\* The probe records: the thread's table is borrowed (it may grow, and
\* allocate, while it is).
StartRecord(t) ==
    /\ Running(t)
    /\ Unmarked(t)
    /\ once = "done"
    /\ acted' = (acted \/ AtWork(t))
    /\ IF borrowed[t]
         THEN /\ fault' = "borrow"
              /\ UNCHANGED <<stack, inside, borrowed>>
         ELSE /\ borrowed' = [borrowed EXCEPT ![t] = TRUE]
              /\ Push(t, "rec")
              /\ inside' = [inside EXCEPT ![t] = TRUE]
              /\ UNCHANGED fault
    /\ UNCHANGED <<once, owner, keeping, holder>>

\* The summary is read: the borrow ends before anything is locked.
EndBorrow(t) ==
    /\ fault = "none"
    /\ Top(t).kind = "rec"
    /\ borrowed' = [borrowed EXCEPT ![t] = FALSE]
    /\ stack' = [stack EXCEPT ![t][Len(stack[t])].kind = "write"]
    /\ UNCHANGED <<inside, once, owner, keeping, holder, fault, acted>>

\* A nearer difference is kept back in the thread's own backlog (or a kept
\* one is forgotten): its lock is held, and the backlog may allocate.
TakeBacklog(t) ==
    /\ Running(t)
    /\ Top(t).kind = "write"
    /\ IF t \in keeping
         THEN /\ fault' = "backlog"
              /\ UNCHANGED <<stack, inside, keeping>>
         ELSE /\ keeping' = keeping \cup {t}
              /\ Push(t, "keep")
              /\ inside' = [inside EXCEPT ![t] = TRUE]
              /\ UNCHANGED fault
    /\ UNCHANGED <<once, owner, borrowed, holder, acted>>

ReleaseBacklog(t) ==
    /\ fault = "none"
    /\ Top(t).kind = "keep"
    /\ keeping' = keeping \ {t}
    /\ inside' = [inside EXCEPT ![t] = Top(t).saved]
    /\ stack' = [stack EXCEPT ![t] = Pop(@)]
    /\ UNCHANGED <<once, owner, borrowed, holder, fault, acted>>

\* What is new goes to the trace, under the tracer's lock.
TakeLock(t) ==
    /\ Running(t)
    /\ Top(t).kind = "write"
    /\ IF t \in holder
         THEN /\ fault' = "lock"
              /\ UNCHANGED <<stack, inside, holder>>
         ELSE /\ holder = {}
              /\ holder' = {t}
              /\ Push(t, "lock")
              /\ inside' = [inside EXCEPT ![t] = TRUE]
              /\ UNCHANGED fault
    /\ UNCHANGED <<once, owner, borrowed, keeping, acted>>

Unlock(t) ==
    /\ fault = "none"
    /\ Top(t).kind = "lock"
    /\ holder' = holder \ {t}
    /\ inside' = [inside EXCEPT ![t] = Top(t).saved]
    /\ stack' = [stack EXCEPT ![t] = Pop(@)]
    /\ UNCHANGED <<once, owner, borrowed, keeping, fault, acted>>

\* The record is done; so is the probe below it.
FinishRecord(t) ==
    /\ fault = "none"
    /\ Top(t).kind = "write"
    /\ inside' = [inside EXCEPT ![t] = Top(t).saved]
    /\ stack' = [stack EXCEPT ![t] = Pop(Pop(@))]
    /\ UNCHANGED <<once, owner, borrowed, keeping, holder, fault, acted>>

Next ==
    \E t \in Threads :
        \/ EnterProbe(t) \/ Allocate(t) \/ Return(t) \/ StandAside(t)
        \/ StartInit(t) \/ InitAgain(t) \/ FinishInit(t)
        \/ Mutate(t) \/ StartRecord(t) \/ EndBorrow(t)
        \/ TakeBacklog(t) \/ ReleaseBacklog(t) \/ TakeLock(t) \/ Unlock(t) \/ FinishRecord(t)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ once \in {"none", "running", "done"}
    /\ fault \in {"none", "once", "borrow", "backlog", "lock"}
    /\ Cardinality(holder) <= 1
    /\ keeping \subseteq Threads
    /\ \A t \in Threads : Len(stack[t]) >= 1 /\ Len(stack[t]) <= MaxDepth

\* No thread waits for itself: not for the initialisation it runs, not for the
\* table it has borrowed, not for a lock it holds.
NoSelfDeadlock == fault = "none"

\* Each way to stop on its own, so that a run with `Guard = FALSE` can show
\* that each one is reachable.
NoOnceFault == fault # "once"
NoBorrowFault == fault # "borrow"
NoBacklogFault == fault # "backlog"
NoLockFault == fault # "lock"

\* The order of `record_cmp`: no lock is taken while the table is borrowed.
NoLockWhileBorrowed ==
    \A t \in Threads, i \in 1..MaxDepth :
        (i <= Len(stack[t]) /\ stack[t][i].kind \in {"keep", "lock"})
            => \A j \in 1..(i - 1) : stack[t][j].kind # "rec"

\* A probe entered while its thread is at runtime work neither records nor mutates.
ReentrantProbeStandsAside == ~acted

\* The mark says exactly whether the thread is at runtime work.
MarkIsExact == Guard => \A t \in Threads : inside[t] = AtWork(t)

\* Somebody can always go on (no thread waits for another in a circle): checked
\* by TLC's deadlock detection; a thread at "user" can always enter a probe or,
\* at the depth limit, every frame above it can be left.
=============================================================================
