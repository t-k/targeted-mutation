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
(*                                                                             *)
(* An outsider may also lock the file through its own description before the  *)
(* run starts (`locking`). Then the run's process cannot take the lock, and a *)
(* sweep after it would find the outsider's lock and stop it. So the run is   *)
(* not started at all (`RefuseUnlocked`: `Watch::spawn` fails when the hook's *)
(* `flock` fails). Since only processes that started after the run are       *)
(* stopped (below), that outsider is safe without this too: TLC finds no     *)
(* violation with `RefuseUnlocked = FALSE`; the run is still refused, so that *)
(* a run that is watched holds the lock.                                     *)
(*                                                                             *)
(* An outsider may also lock the file after the run's lock was let go         *)
(* (`LockByName` in any phase), and unlock it again (`Unlock`). On macOS the   *)
(* flag that `lsof` reads stays on a description after its lock is released   *)
(* (`StaleFlag`): such an outsider is listed as a holder while the run's lock *)
(* is held by a leftover. The sweep stops only processes that started when   *)
(* the run started or later (`StartFilter`; `Late` are the outsiders that did *)
(* so). With `StartFilter = FALSE` (the tool before that fix) TLC finds an    *)
(* outsider that started before the run stopped (OnlyTheRuns fails).          *)
(*                                                                             *)
(* What is left: an outsider of the same user that started after the run and *)
(* locked the run's private file deliberately can be stopped (`OnlyTheRuns`  *)
(* allows `Late`).                                                            *)
(*                                                                             *)
(* Not modelled: starts are taken as exactly ordered and always known. In the  *)
(* code the run's start is read before it is spawned, from the clock process   *)
(* starts are told by, so it is known even if the run's process is gone at     *)
(* once. But Linux tells starts in clock ticks: an older process started in    *)
(* the same tick as the run counts as `Late`. And macOS tells them by the time *)
(* of day: a clock set back while the run is going makes what it starts look  *)
(* older, so it is not stopped (it is left, and said to be).                  *)
EXTENDS Naturals, FiniteSets

CONSTANTS Procs,      \* processes the run may start, the run itself included
          Outsiders,  \* processes of somebody else that may open the file by its name
          MaxForks,   \* how many processes may be started after the run began
          Reports,    \* the system says which open descriptions hold the lock
          RefuseUnlocked, \* a run whose process could not take the lock is not started
          Late,       \* the outsiders that start after the run started (the others before)
          StaleFlag,  \* a description that was locked is still listed after it unlocked (macOS)
          StartFilter \* only processes that started since the run are stopped

ASSUME Late \subseteq Outsiders

AllProcs == Procs \cup Outsiders
Parents == Procs \cup {"me", "other", "none"}

VARIABLES subreaper,  \* whether this tool process is PID 1 or a subreaper
          phase,      \* "open", "running", "sweeping", "done", "left"
          root,       \* initial direct child process started for the run (or "none")
          has,        \* processes that hold the locked description
          opened,     \* outsiders that have the file open by its name
          locking,    \* outsiders that hold a lock through their own description
          unlocked,   \* outsiders that held one and let it go (the description stays open)
          parent,     \* current parent of every process in AllProcs
          active,     \* ACTIVE_CHILDREN: live direct children started by `Watch::spawn`
          listed,     \* the listing the sweep is working on
          stopped,    \* everything the sweep ever stopped
          forks       \* processes started so far

vars == <<subreaper, phase, root, has, opened, locking, unlocked, parent, active, listed, stopped, forks>>

Init == /\ subreaper \in {FALSE, TRUE}
        /\ phase = "open"
        /\ root = "none"
        /\ has = {}
        /\ opened = {}
        /\ locking = {}
        /\ unlocked = {}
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
           /\ o \in Late => phase # "open"
           /\ opened' = opened \cup {o}
           /\ UNCHANGED <<subreaper, phase, root, has, locking, unlocked, parent, active, listed, stopped, forks>>

\* Closing the file lets go of the lock taken through it.
Close(o) == /\ o \in opened
            /\ opened' = opened \ {o}
            /\ locking' = locking \ {o}
            /\ unlocked' = unlocked \ {o}
            /\ UNCHANGED <<subreaper, phase, root, has, parent, active, listed, stopped, forks>>

\* An outsider that has the file open locks it, whenever nobody holds the lock (until
\* the sweep is over: what comes after is no business of this run's).
LockByName(o) == /\ phase \in {"open", "running", "sweeping"}
                 /\ o \in opened
                 /\ locking = {} /\ has = {}
                 /\ locking' = {o}
                 /\ unlocked' = unlocked \ {o}
                 /\ UNCHANGED <<subreaper, phase, root, has, opened, parent, active, listed, stopped, forks>>

\* And lets it go again, keeping the file open.
Unlock(o) == /\ o \in locking
             /\ locking' = locking \ {o}
             /\ unlocked' = unlocked \cup {o}
             /\ UNCHANGED <<subreaper, phase, root, has, opened, parent, active, listed, stopped, forks>>

\* The run starts: its own process opens and locks the file, and `Watch::spawn`
\* registers it in `active`. If the lock is somebody else's, the process has the file
\* without the lock.
Start(p) == /\ phase = "open"
            /\ locking = {} \/ ~RefuseUnlocked
            /\ root' = p
            /\ has' = IF locking = {} THEN {p} ELSE {}
            /\ parent' = [parent EXCEPT ![p] = "me"]
            /\ active' = active \cup {p}
            /\ phase' = "running"
            /\ UNCHANGED <<subreaper, opened, locking, unlocked, listed, stopped, forks>>

\* The hook's `flock` fails: the command is not started, and there is no sweep.
Refused == /\ phase = "open"
           /\ locking # {}
           /\ RefuseUnlocked
           /\ phase' = "refused"
           /\ UNCHANGED <<subreaper, root, has, opened, locking, unlocked, parent, active, listed, stopped, forks>>

\* A process with the description starts another, which inherits it with `p` as parent.
Fork(p, q) == /\ phase \in {"running", "sweeping"}
              /\ p \in has
              /\ q \notin has /\ q \notin stopped /\ q # root
              /\ forks < MaxForks
              /\ has' = has \cup {q}
              /\ parent' = [parent EXCEPT ![q] = p]
              /\ forks' = forks + 1
              /\ UNCHANGED <<subreaper, phase, root, opened, locking, unlocked, active, listed, stopped>>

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
           /\ UNCHANGED <<subreaper, phase, root, opened, locking, unlocked, listed, stopped, forks>>

\* The run's direct child has ended and been collected (`Watch::finish` clears its active entry).
RunOver == /\ phase = "running"
           /\ root \notin has
           /\ phase' = "sweeping"
           /\ UNCHANGED <<subreaper, root, has, opened, locking, unlocked, parent, active, listed, stopped, forks>>

\* The lock is free: nobody has a locked description. Who has the file open by its
\* name without a lock does not keep the sweep from ending.
Free == /\ phase = "sweeping"
        /\ has = {} /\ locking = {}
        /\ phase' = "done"
        /\ UNCHANGED <<subreaper, root, has, opened, locking, unlocked, parent, active, listed, stopped, forks>>

\* The lock is held: of all who have the *file* open (`has \cup opened`), keep those
\* whose description is locked and who match `IsLeftCandidate`.
Locked(p) == Reports /\ (p \in has \/ p \in locking \/ (StaleFlag /\ p \in unlocked))

\* Started when the run started or later: what the run starts, and the late outsiders.
StartedSince(p) == p \in Procs \/ p \in Late

List == /\ phase = "sweeping"
        /\ has \cup locking # {}
        /\ listed = {}
        /\ listed' = {p \in has \cup opened : Locked(p) /\ IsLeftCandidate(p)
                                             /\ (StartFilter => StartedSince(p))}
        /\ UNCHANGED <<subreaper, phase, root, has, opened, locking, unlocked, parent, active, stopped, forks>>

\* Stop one of the listed. It may have ended since; if it had living children, they reparent.
Stop(p) == /\ phase = "sweeping"
           /\ p \in listed
           /\ listed' = listed \ {p}
           /\ has' = has \ {p}
           /\ locking' = locking \ {p}
           /\ unlocked' = unlocked \ {p}
           /\ opened' = opened \ {p}
           /\ parent' = ReparentChildren(p)
           /\ active' = active \ {p}
           /\ stopped' = stopped \cup {p}
           /\ UNCHANGED <<subreaper, phase, root, forks>>

\* The patience of the sweep is over while the lock is still held: it says that somebody
\* was left. Without the system's report this is how every sweep of a held lock ends.
GiveUp == /\ phase = "sweeping"
          /\ has \cup locking # {}
          /\ listed = {}
          /\ phase' = "left"
          /\ UNCHANGED <<subreaper, root, has, opened, locking, unlocked, parent, active, listed, stopped, forks>>

Next == \/ \E o \in Outsiders : Open(o) \/ Close(o)
        \/ \E p \in Procs : Start(p) \/ Exit(p)
        \/ \E p \in AllProcs : Stop(p)
        \/ \E p, q \in Procs : Fork(p, q)
        \/ \E o \in Outsiders : LockByName(o) \/ Unlock(o)
        \/ RunOver \/ Free \/ List \/ GiveUp \/ Refused
        \/ (phase \in {"done", "left", "refused"} /\ UNCHANGED vars)

Spec == /\ Init /\ [][Next]_vars
        /\ WF_vars(Free) /\ WF_vars(List)
        /\ \A p \in AllProcs : WF_vars(Stop(p))
        \* The sweep gives up at its deadline, however often a lock comes and goes.
        /\ SF_vars(GiveUp)

TypeOK == /\ subreaper \in {FALSE, TRUE}
          /\ phase \in {"open", "running", "sweeping", "done", "left", "refused"}
          /\ root \in Procs \cup {"none"}
          /\ has \subseteq Procs
          /\ opened \subseteq Outsiders
          /\ locking \subseteq opened
          /\ unlocked \subseteq opened
          /\ parent \in [AllProcs -> Parents]
          /\ active \subseteq Procs
          /\ listed \subseteq AllProcs
          /\ stopped \subseteq AllProcs

\* Nobody but what the run left is ever stopped: not a process that merely has the file
\* open, not the run's direct child while it is registered, and nothing before the sweep.
\* (What is left: a late outsider, which can only be listed after it locked the file.)
OnlyTheRuns == /\ stopped \cap (Outsiders \ Late) = {}
               /\ stopped \subseteq Procs \cup Late
               /\ (phase \in {"open", "running"} => stopped = {})

\* Without the system's report of who holds the lock, nobody is stopped at all.
NoEvidenceNoStop == ~Reports => stopped = {}

\* When the sweep says it is done, nobody holds the lock.
DoneIsClean == phase = "done" => has = {} /\ locking = {}

\* A run that is over is cleaned up in the end (even when orphans reparent to `"me"`),
\* or the sweep says that somebody was left.
Cleans == (phase = "sweeping") ~> (phase \in {"done", "left"})
=============================================================================
