-------------------------- MODULE CampaignCheckpoint --------------------------
EXTENDS FiniteSets, Sequences

CONSTANTS Phases, Jobs, Campaigns, Inventories, Absent

(* A context represents the campaign and the phase's ordered candidate identities.
   The persistent history holds only the most recent inventory per phase.
   The tail models one serialized write that can tear before it commits.
   `last` is the campaign the log started last. Opening the log compacts it: the last
   record of every phase (of whatever campaign), the last campaign and whether it
   completed are written to a staged file, which replaces the log by a rename; a crash
   before the rename leaves the log as it was and the staged file is discarded. *)
VARIABLES identities, committed, tail, running, active, done,
          before, reused, exact, complete, last, staged

vars == <<identities, committed, tail, running, active, done,
          before, reused, exact, complete, last, staged>>

Contexts == Campaigns \X Inventories
NoStage == [none |-> TRUE]

Empty == [p \in Phases |-> {}]
NoTail == <<>>

Init ==
    /\ identities = [p \in Phases |-> Absent]
    /\ committed = Empty
    /\ tail = NoTail
    /\ running = FALSE
    /\ active = {}
    /\ done = {}
    /\ before = Empty
    /\ reused = Empty
    /\ exact = {}
    /\ complete = FALSE
    /\ last = Absent
    /\ staged = NoStage

Start(c) ==
    /\ ~running
    /\ tail = NoTail
    /\ staged = NoStage
    /\ last' = c
    /\ running' = TRUE
    /\ active' = {}
    /\ done' = {}
    /\ before' = Empty
    /\ reused' = Empty
    /\ exact' = {}
    /\ complete' = FALSE
    /\ UNCHANGED <<identities, committed, tail, staged>>

Begin(p, ctx) ==
    /\ running
    /\ tail = NoTail
    /\ ctx[1] = last
    /\ p \notin active
    /\ active' = active \cup {p}
    /\ before' = [before EXCEPT ![p] = committed[p]]
    /\ IF identities[p] = ctx
          THEN /\ exact' = exact \cup {p}
               /\ reused' = [reused EXCEPT ![p] = committed[p]]
               /\ UNCHANGED committed
          ELSE /\ committed' = [committed EXCEPT ![p] = {}]
               /\ UNCHANGED <<exact, reused>>
    /\ identities' = [identities EXCEPT ![p] = ctx]
    /\ UNCHANGED <<tail, running, done, complete, last, staged>>

Write(p, j) ==
    /\ running
    /\ tail = NoTail
    /\ p \in active \ done
    /\ j \notin committed[p]
    /\ tail' = <<p, j>>
    /\ UNCHANGED <<identities, committed, running, active, done,
                  before, reused, exact, complete, last, staged>>

Commit ==
    /\ running
    /\ tail # NoTail
    /\ LET p == tail[1]
           j == tail[2]
       IN committed' = [committed EXCEPT ![p] = @ \cup {j}]
    /\ tail' = NoTail
    /\ UNCHANGED <<identities, running, active, done,
                  before, reused, exact, complete, last, staged>>

Crash ==
    /\ running
    /\ running' = FALSE
    /\ active' = {}
    /\ done' = {}
    /\ before' = Empty
    /\ reused' = Empty
    /\ exact' = {}
    /\ UNCHANGED <<identities, committed, tail, complete, last, staged>>

Recover ==
    /\ ~running
    /\ tail # NoTail
    /\ tail' = NoTail
    /\ UNCHANGED <<identities, committed, running, active, done,
                  before, reused, exact, complete, last, staged>>

\* Opening the log: what it replays to is staged.
CompactStage ==
    /\ ~running
    /\ tail = NoTail
    /\ staged = NoStage
    /\ last # Absent
    /\ staged' = [ids |-> identities, jobs |-> committed, last |-> last,
                  complete |-> complete]
    /\ UNCHANGED <<identities, committed, tail, running, active, done,
                  before, reused, exact, complete, last>>

\* The staged file replaces the log (rename).
CompactCommit ==
    /\ staged # NoStage
    /\ identities' = staged.ids
    /\ committed' = staged.jobs
    /\ last' = staged.last
    /\ complete' = staged.complete
    /\ staged' = NoStage
    /\ UNCHANGED <<tail, running, active, done, before, reused, exact>>

\* A crash before the rename: the log is as it was, the staged file is discarded.
CompactCrash ==
    /\ staged # NoStage
    /\ staged' = NoStage
    /\ UNCHANGED <<identities, committed, tail, running, active, done,
                  before, reused, exact, complete, last>>

FinishPhase(p) ==
    /\ running
    /\ tail = NoTail
    /\ p \in active \ done
    /\ committed[p] = Jobs
    /\ done' = done \cup {p}
    /\ UNCHANGED <<identities, committed, tail, running, active,
                  before, reused, exact, complete, last, staged>>

FinishCampaign ==
    /\ running
    /\ tail = NoTail
    /\ active = done
    /\ running' = FALSE
    /\ complete' = TRUE
    /\ UNCHANGED <<identities, committed, tail, active, done, before, reused, exact,
                  last, staged>>

\* A run can finish without marking the campaign complete when some phase left
\* unevaluated (`Unable`) candidates unrecorded so a later run retries them.
LeavePartial ==
    /\ running
    /\ tail = NoTail
    /\ active # done
    /\ running' = FALSE
    /\ active' = {}
    /\ done' = {}
    /\ before' = Empty
    /\ reused' = Empty
    /\ exact' = {}
    /\ complete' = FALSE
    /\ UNCHANGED <<identities, committed, tail, last, staged>>

Next ==
    \/ \E c \in Campaigns : Start(c)
    \/ \E p \in Phases, ctx \in Contexts : Begin(p, ctx)
    \/ \E p \in Phases, j \in Jobs : Write(p, j)
    \/ Commit
    \/ Crash
    \/ Recover
    \/ CompactStage
    \/ CompactCommit
    \/ CompactCrash
    \/ \E p \in Phases : FinishPhase(p)
    \/ FinishCampaign
    \/ LeavePartial

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ identities \in [Phases -> Contexts \cup {Absent}]
    /\ committed \in [Phases -> SUBSET Jobs]
    /\ tail \in {NoTail} \cup (Phases \X Jobs)
    /\ running \in BOOLEAN
    /\ active \subseteq Phases
    /\ done \subseteq active
    /\ before \in [Phases -> SUBSET Jobs]
    /\ reused \in [Phases -> SUBSET Jobs]
    /\ exact \subseteq active
    /\ complete \in BOOLEAN
    /\ last \in Campaigns \cup {Absent}

ResumeOnlyExact ==
    \A p \in active :
        /\ reused[p] = IF p \in exact THEN before[p] ELSE {}
        /\ reused[p] \subseteq committed[p]

TailIsPending ==
    tail = NoTail \/ tail[2] \notin committed[tail[1]]

CompletionSound ==
    /\ \A p \in done : committed[p] = Jobs
    /\ complete => ~running /\ active = done /\ tail = NoTail

\* Compaction happens on open, before the run starts, and stages exactly the last
\* campaign's records.
StagedOnlyWhenIdle == staged # NoStage => ~running /\ tail = NoTail

\* What is staged is what the log replays to: every phase's last record, of the last
\* campaign and of earlier ones (a later run may start an earlier campaign again).
StagedIsTheLog ==
    staged # NoStage =>
        /\ staged.ids = identities
        /\ staged.jobs = committed
        /\ staged.last = last
        /\ staged.complete = complete

\* No step of compaction, whether it is committed or crashes, loses or changes a
\* recorded outcome of any phase, the campaign started last or its completion.
CompactionKeepsTheLog ==
    [][staged # NoStage =>
        /\ identities' = identities
        /\ committed' = committed
        /\ last' = last
        /\ complete' = complete]_vars

=============================================================================
