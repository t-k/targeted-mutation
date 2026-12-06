---------------------------- MODULE ForkedProbe ----------------------------
(* A child made by `fork` runs code of the crate under test before its `exec`
   (a `pre_exec` hook). It has one thread, the one that forked, and every lock
   and every allocator state of the parent as they were at that instant: a
   lock held by another thread of the parent stays held for ever, and an
   allocator that is not made for `fork` may wait for ever too. A probe run
   there must neither wait for the settings, nor allocate, nor take a lock.

   The runtime (src/runtime/tmt_rt.rs):
   - `state()` returns the settings if they have been read. Otherwise the
     process claims `HOME` with its id before it reads them; a process that
     finds `HOME` claimed by another id is a child forked while they were being
     read and gets `FORKED` (nothing to do) instead of waiting for them.
   - A record looks at an entry of the thread's table without asking which
     process it is in only when the thread has opened that table before (a
     look allocates nothing then) and the entry is there. Anything else (the
     first look, a new page) asks `tracer()`, which is nothing in a child.

   A child of a process that had not started to read the settings ("cold")
   cannot tell that it is one: it reads them as a process of its own. That is
   the one case left, and it is what `ColdOnly` allows.

   `Fixed = FALSE` is the runtime before: the table is looked at and grown
   before the process is asked about, and a child waits for settings that a
   thread of the parent was reading. TLC then violates `ChildAllocatesOnlyCold`
   and `ChildNeverWaits` (checked by hand with a copy of the configuration
   that sets `Fixed = FALSE`). *)
EXTENDS Naturals

CONSTANTS Fixed

VARIABLES
    settings,  \* parent: "none", "reading" (HOME claimed, a thread reads), "read"
    opened,    \* the forking thread had opened its table before the fork
    entry,     \* the entry the child's probe needs is in that table
    forked,    \* the fork has happened
    child,     \* the child's probe: "idle", "running", "done", "waiting"
    allocated, \* ghost: the child's probe allocated or took a lock
    cold       \* the child read the settings as a process of its own

vars == <<settings, opened, entry, forked, child, allocated, cold>>

Init ==
    /\ settings = "none"
    /\ opened = FALSE
    /\ entry = FALSE
    /\ forked = FALSE
    /\ child = "idle"
    /\ allocated = FALSE
    /\ cold = FALSE

\* The parent, before the fork.
StartReading == ~forked /\ settings = "none" /\ settings' = "reading"
                /\ UNCHANGED <<opened, entry, forked, child, allocated, cold>>
FinishReading == ~forked /\ settings = "reading" /\ settings' = "read"
                 /\ UNCHANGED <<opened, entry, forked, child, allocated, cold>>
\* The forking thread records (only once the settings are read, as it reads them first).
OpenTable == ~forked /\ settings = "read" /\ opened' = TRUE /\ entry' \in BOOLEAN
             /\ UNCHANGED <<settings, forked, child, allocated, cold>>

Fork == ~forked /\ forked' = TRUE /\ child' = "running"
        /\ UNCHANGED <<settings, opened, entry, allocated, cold>>

\* The child's probe, in one step: what it does with the settings, then with its table.
Probe ==
    /\ child = "running"
    /\ CASE settings = "none" ->
              \* Cold: reads the settings itself and records as the process it takes itself for.
              /\ child' = "done" /\ allocated' = TRUE /\ cold' = TRUE
         [] settings = "reading" ->
              IF Fixed
              THEN \* `HOME` names the parent: `FORKED`, nothing to do.
                   /\ child' = "done" /\ UNCHANGED <<allocated, cold>>
              ELSE \* Waits for the once-cell that a thread of the parent holds.
                   /\ child' = "waiting" /\ UNCHANGED <<allocated, cold>>
         [] settings = "read" ->
              /\ child' = "done"
              /\ allocated' = IF Fixed THEN FALSE        \* a look, or `tracer()` says no
                                       ELSE ~(opened /\ entry) \* first look or growth
              /\ UNCHANGED cold
    /\ UNCHANGED <<settings, opened, entry, forked>>

\* Nothing is left to do once the probe has run (or waits for ever, before the fix).
Over == child \in {"done", "waiting"} /\ UNCHANGED vars

Next == StartReading \/ FinishReading \/ OpenTable \/ Fork \/ Probe \/ Over

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ settings \in {"none", "reading", "read"}
    /\ child \in {"idle", "running", "done", "waiting"}
    /\ {opened, entry, forked, allocated, cold} \subseteq BOOLEAN

\* The child allocates or locks only where it cannot know that it is a child.
ChildAllocatesOnlyCold == allocated => cold

\* The child never waits for what a thread of the parent was doing.
ChildNeverWaits == child # "waiting"
=============================================================================
