--------------------------- MODULE CheckpointFile ---------------------------
(* `--checkpoint FILE` names a file that runs with work directories of their own can
   share, so the lock on the work directory does not cover it. A run opens the file,
   takes a lock on what it opened, and checks that the name still leads there: a run
   before it may have replaced the file by a compacted one (written under another name,
   then renamed). The new file is locked before it gets the name, and the run closes the
   old one, which ends the lock on that.

   Files are numbered in the order they are made; `name` is the one the name leads to.
   `Bug` switches on a wrong variant, to see that the invariants tell it apart:
     "none"            as implemented (src/checkpoint.rs, `open_with`, `compact`)
     "no_recheck"      the file that was locked is used without looking at the name again
     "staged_unlocked" the compacted file gets the name without a lock *)
EXTENDS Naturals, FiniteSets

CONSTANTS Runs, MaxFiles, Bug

VARIABLES
    name,     \* the file the name leads to
    made,     \* how many files there have been
    holder,   \* holder[f]: the run that has the lock on file f, or "none"
    state,    \* "idle", "opened", "locked", "using", "refused" or "done"
    open,     \* open[r]: the file the run has open (0: none)
    records,  \* records[f]: the runs with a result in file f
    wrote     \* ghost: the runs that have recorded a result

vars == <<name, made, holder, state, open, records, wrote>>

Init ==
    /\ name = 1
    /\ made = 1
    /\ holder = [f \in 1..MaxFiles |-> "none"]
    /\ state = [r \in Runs |-> "idle"]
    /\ open = [r \in Runs |-> 0]
    /\ records = [f \in 1..MaxFiles |-> {}]
    /\ wrote = {}

Open(r) ==
    /\ state[r] = "idle"
    /\ open' = [open EXCEPT ![r] = name]
    /\ state' = [state EXCEPT ![r] = "opened"]
    /\ UNCHANGED <<name, made, holder, records, wrote>>

\* Never waits: a file that another run has is refused.
Lock(r) ==
    /\ state[r] = "opened"
    /\ IF holder[open[r]] = "none"
         THEN /\ holder' = [holder EXCEPT ![open[r]] = r]
              /\ state' = [state EXCEPT ![r] = "locked"]
              /\ UNCHANGED open
         ELSE /\ state' = [state EXCEPT ![r] = "refused"]
              /\ open' = [open EXCEPT ![r] = 0]
              /\ UNCHANGED holder
    /\ UNCHANGED <<name, made, records, wrote>>

\* Whether the name still leads to what is locked; otherwise from the beginning.
Check(r) ==
    /\ state[r] = "locked"
    /\ IF open[r] = name \/ Bug = "no_recheck"
         THEN /\ state' = [state EXCEPT ![r] = "using"]
              /\ UNCHANGED <<holder, open>>
         ELSE /\ holder' = [holder EXCEPT ![open[r]] = "none"]
              /\ open' = [open EXCEPT ![r] = 0]
              /\ state' = [state EXCEPT ![r] = "idle"]
    /\ UNCHANGED <<name, made, records, wrote>>

\* The rename, with the new file already locked, and the end of the lock on the old one.
\* A run that dies between the two leaves neither lock: `Crash`.
Compact(r) ==
    /\ state[r] = "using" /\ made < MaxFiles
    /\ made' = made + 1
    /\ name' = made + 1
    /\ records' = [records EXCEPT ![made + 1] = records[open[r]]]
    /\ holder' = [holder EXCEPT
                    ![made + 1] = IF Bug = "staged_unlocked" THEN "none" ELSE r,
                    ![open[r]] = "none"]
    /\ open' = [open EXCEPT ![r] = made + 1]
    /\ UNCHANGED <<state, wrote>>

Record(r) ==
    /\ state[r] = "using" /\ r \notin wrote
    /\ records' = [records EXCEPT ![open[r]] = @ \cup {r}]
    /\ wrote' = wrote \cup {r}
    /\ UNCHANGED <<name, made, holder, state, open>>

\* The end of a run, whether it finished or was killed: the system closes its files.
Crash(r) ==
    /\ state[r] \in {"opened", "locked", "using"}
    /\ holder' = [f \in 1..MaxFiles |-> IF holder[f] = r THEN "none" ELSE holder[f]]
    /\ open' = [open EXCEPT ![r] = 0]
    /\ state' = [state EXCEPT ![r] = "done"]
    /\ UNCHANGED <<name, made, records, wrote>>

Next == \E r \in Runs :
    Open(r) \/ Lock(r) \/ Check(r) \/ Compact(r) \/ Record(r) \/ Crash(r)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ name \in 1..made /\ made \in 1..MaxFiles
    /\ holder \in [1..MaxFiles -> Runs \cup {"none"}]
    /\ open \in [Runs -> 0..MaxFiles]

\* Two runs never write to the checkpoint at the same time.
OneRunAtATime == Cardinality({r \in Runs : state[r] = "using"}) <= 1

\* What a run recorded is in the file that the next one reads.
NothingRecordedIsLost == wrote \subseteq records[name]
=============================================================================
