------------------------------ MODULE Leftovers ------------------------------
(* What a run of the tests leaves running is found by a file it passes on.     *)
(* src/leftovers.rs.                                                           *)
(*                                                                             *)
(* The run's own process opens a file and locks it through that open           *)
(* description, between its fork and its exec. Whatever the run starts has the *)
(* description too. After the run, the lock is held as long as some process    *)
(* has the description; the tool lists who has it and stops them, again and    *)
(* again, because a process may start another between the listing and the      *)
(* stop.                                                                       *)
(*                                                                             *)
(* The tool itself never has the locked description, so no other command that  *)
(* it starts has a copy: the holders are the run and what descends from it     *)
(* (`has \subseteq Procs`). The file can also be opened by its name by         *)
(* anybody (`Outsiders`: a file watcher, an indexer, a backup). Such a process *)
(* has a description of its own, without the lock; it is listed by a look at   *)
(* who has the *file* open, and must never be stopped. So the listing keeps    *)
(* only those whose description is locked (`/proc/<pid>/fdinfo`, the file      *)
(* flags of `lsof`). Where the system does not say which descriptions are      *)
(* locked (`Reports = FALSE`), the listing is empty: nobody is stopped and the *)
(* sweep ends by saying that somebody was left.                                *)
(*                                                                             *)
(* Under PID 1 or a subreaper (`subreaper = TRUE`), orphaned descendants of    *)
(* the run report `parent = "me"` once their parent exits, so `List` separates *)
(* them from the run's direct child (registered in `active` by `Watch::spawn`) *)
(* using the exact `is_left_candidate` predicate from `src/leftovers.rs`.      *)
EXTENDS Naturals, FiniteSets

CONSTANTS Procs,      \* processes the run may start, the run itself included
          Outsiders,  \* processes of somebody else that may open the file by its name
          MaxForks,   \* how many processes may be started after the run began
          Reports     \* the system says which open descriptions hold the lock

AllProcs == Procs \cup Outsiders
Parents == Procs \cup {"me", "other", "none"}

VARIABLES subreaper,  \* whether this tool process is PID 1 or a subreaper
          phase,      \* "open", "running", "sweeping", "done", "left"
          root,       \* initial direct child process started for the run (or "none")
          has,        \* processes that hold the locked description
          opened,     \* outsiders that have the file open by its name (no lock)
          parent,     \* current parent of every process in AllProcs
          active,     \* ACTIVE_CHILDREN: live direct children started by `Watch::spawn`
          listed,     \* the listing the sweep is working on
          stopped,    \* everything the sweep ever stopped
          forks       \* processes started so far

vars == <<subreaper, phase, root, has, opened, parent, active, listed, stopped, forks>>

Init == /\ subreaper \in {FALSE, TRUE}
        /\ phase = "open"
        /\ root = "none"
        /\ has = {}
        /\ opened = {}
        /\ parent = [p \in AllProcs |-> IF p \in Outsiders THEN "other" ELSE "none"]
        /\ active = {}
        /\ listed = {}
        /\ stopped = {}
        /\ forks = 0

\* Matches `is_left_candidate(pid, me, parent, active_child, subreaper)` in `src/leftovers.rs`
\* (`pid != me` holds by construction because `"me" \notin AllProcs`).
IsLeftCandidate(p) ==
    /\ parent[p] # "none"
    /\ (parent[p] # "me" \/ (subreaper /\ p \notin active))

\* Somebody else opens the file by its name, or closes it again, at any time.
Open(o) == /\ o \notin opened
           /\ opened' = opened \cup {o}
           /\ UNCHANGED <<subreaper, phase, root, has, parent, active, listed, stopped, forks>>

Close(o) == /\ o \in opened
            /\ opened' = opened \ {o}
            /\ UNCHANGED <<subreaper, phase, root, has, parent, active, listed, stopped, forks>>

\* The run starts: its own process opens and locks the file, and `Watch::spawn`
\* registers it in `active`.
Start(p) == /\ phase = "open"
            /\ root' = p
            /\ has' = {p}
            /\ parent' = [parent EXCEPT ![p] = "me"]
            /\ active' = active \cup {p}
            /\ phase' = "running"
            /\ UNCHANGED <<subreaper, opened, listed, stopped, forks>>

\* A process with the description starts another, which inherits it with `p` as parent.
Fork(p, q) == /\ phase \in {"running", "sweeping"}
              /\ p \in has
              /\ q \notin has /\ q \notin stopped /\ q # root
              /\ forks < MaxForks
              /\ has' = has \cup {q}
              /\ parent' = [parent EXCEPT ![q] = p]
              /\ forks' = forks + 1
              /\ UNCHANGED <<subreaper, phase, root, opened, active, listed, stopped>>

\* Helper: when `p` exits, its living children in `has` are reparented to `"me"` under
\* PID 1 / subreaper, or to `"other"` (init) otherwise.
ReparentChildren(p) ==
    [x \in AllProcs |->
        IF x = p THEN "none"
        ELSE IF x \in has /\ parent[x] = p THEN (IF subreaper THEN "me" ELSE "other")
        ELSE parent[x]]

\* A process ends by itself (reparenting any living children it spawned).
Exit(p) == /\ phase \in {"running", "sweeping"}
           /\ p \in has
           /\ has' = has \ {p}
           /\ parent' = ReparentChildren(p)
           /\ active' = active \ {p}
           /\ UNCHANGED <<subreaper, phase, root, opened, listed, stopped, forks>>

\* The run's direct child has ended and been collected (`Watch::finish` clears its active entry).
RunOver == /\ phase = "running"
           /\ root \notin has
           /\ phase' = "sweeping"
           /\ UNCHANGED <<subreaper, root, has, opened, parent, active, listed, stopped, forks>>

\* The lock is free: nobody has the locked description. Who has the file open by its
\* name does not hold the lock and does not keep the sweep from ending.
Free == /\ phase = "sweeping"
        /\ has = {}
        /\ phase' = "done"
        /\ UNCHANGED <<subreaper, root, has, opened, parent, active, listed, stopped, forks>>

\* The lock is held: of all who have the *file* open (`has \cup opened`), keep those
\* whose description is locked and who match `IsLeftCandidate`.
Locked(p) == Reports /\ p \in has

List == /\ phase = "sweeping"
        /\ has # {}
        /\ listed = {}
        /\ listed' = {p \in has \cup opened : Locked(p) /\ IsLeftCandidate(p)}
        /\ UNCHANGED <<subreaper, phase, root, has, opened, parent, active, stopped, forks>>

\* Stop one of the listed. It may have ended since; if it had living children, they reparent.
Stop(p) == /\ phase = "sweeping"
           /\ p \in listed
           /\ listed' = listed \ {p}
           /\ has' = has \ {p}
           /\ parent' = ReparentChildren(p)
           /\ active' = active \ {p}
           /\ stopped' = stopped \cup {p}
           /\ UNCHANGED <<subreaper, phase, root, opened, forks>>

\* The patience of the sweep is over while the lock is still held: it says that somebody
\* was left. Without the system's report this is how every sweep of a held lock ends.
GiveUp == /\ phase = "sweeping"
          /\ has # {}
          /\ listed = {}
          /\ phase' = "left"
          /\ UNCHANGED <<subreaper, root, has, opened, parent, active, listed, stopped, forks>>

Next == \/ \E o \in Outsiders : Open(o) \/ Close(o)
        \/ \E p \in Procs : Start(p) \/ Exit(p)
        \/ \E p \in AllProcs : Stop(p)
        \/ \E p, q \in Procs : Fork(p, q)
        \/ RunOver \/ Free \/ List \/ GiveUp
        \/ (phase \in {"done", "left"} /\ UNCHANGED vars)

Spec == /\ Init /\ [][Next]_vars
        /\ WF_vars(Free) /\ WF_vars(List)
        /\ \A p \in AllProcs : WF_vars(Stop(p))
        /\ (~Reports => WF_vars(GiveUp))

TypeOK == /\ subreaper \in {FALSE, TRUE}
          /\ phase \in {"open", "running", "sweeping", "done", "left"}
          /\ root \in Procs \cup {"none"}
          /\ has \subseteq Procs
          /\ opened \subseteq Outsiders
          /\ parent \in [AllProcs -> Parents]
          /\ active \subseteq Procs
          /\ listed \subseteq AllProcs
          /\ stopped \subseteq AllProcs

\* Nobody but what the run left is ever stopped: not a process that merely has the file
\* open, not the run's direct child while it is registered, and nothing before the sweep.
OnlyTheRuns == /\ stopped \cap Outsiders = {}
               /\ stopped \subseteq Procs
               /\ (phase \in {"open", "running"} => stopped = {})

\* Without the system's report of who holds the lock, nobody is stopped at all.
NoEvidenceNoStop == ~Reports => stopped = {}

\* When the sweep says it is done, nobody holds the lock.
DoneIsClean == phase = "done" => has = {}

\* A run that is over is cleaned up in the end (even when orphans reparent to `"me"`),
\* or the sweep says that somebody was left.
Cleans == (phase = "sweeping") ~> (phase \in {"done", "left"})
=============================================================================
