---------------------------- MODULE InterruptReap ----------------------------
(* Cooperative stop on a signal: src/interrupt.rs and the reaping in            *)
(* src/driver/runner.rs.                                                        *)
(*                                                                              *)
(* Workers run in process groups of their own, so no signal sent to the tool    *)
(* reaches them: the tool has to stop and reap them itself before it exits.     *)
(* Every signal that can be caught and ends a process by default is handled the *)
(* same way (SIGINT, SIGTERM, SIGHUP, SIGQUIT). SIGHUP and SIGQUIT keep the     *)
(* disposition "ignored" if they had it when the tool started (`nohup`): such a *)
(* signal changes nothing.                                                      *)
(*                                                                              *)
(* Not modelled, because no handler can run: SIGKILL and an out-of-memory kill. *)
(* There the tool is gone at once and `NoOrphanedWorkers` does not hold; on     *)
(* Linux the direct children are then killed by the kernel                      *)
(* (PR_SET_PDEATHSIG), elsewhere they run on until their own end.               *)
(*                                                                              *)
(* Before the campaign, the output of a command that has ended is read          *)
(* (`reading`: cargo metadata, a listing of tests). A helper it started in a    *)
(* group of its own may keep that output open for ever (`helper = "holds"`).    *)
(* With `BoundedJoin` (src/driver/runner.rs: PipeReader, PIPE_GRACE) the wait   *)
(* ends after a grace, and reacts to a signal meanwhile; without it (the tool   *)
(* before that fix) TLC finds a run stuck for ever (a deadlock, or            *)
(* EventuallyEnds with -deadlock).                                              *)
(*                                                                              *)
(* After the campaign (`finishing`), the baseline waits for its lock, which     *)
(* another writer may hold for a while. A signal there leaves the baseline as  *)
(* it was, and with `KeepReport` (the driver marks the report interrupted) the *)
(* report is given all the same; without it (the tool before that fix) TLC     *)
(* finds a finished campaign whose report is lost (ReportOfAFinishedCampaign). *)
(* The last check for a signal and the rename are two steps (`renaming`): a    *)
(* signal between them still lets the rename happen, and the run then ends as *)
(* interrupted with the new baseline (BaselineOnlyIfNoSignalWasSeen).         *)
EXTENDS Naturals, FiniteSets

CONSTANTS Workers,
          BoundedJoin,  \* the output of an ended command is waited for a grace only
          KeepReport    \* a signal while the baseline waits keeps the report

VARIABLES
    cli,              \* "scheduling" | "draining" | "exited"
    interrupts,       \* 0 | 1 | 2
    first_signal,     \* "none" | one of Signals
    ignored,          \* the signals that were ignored when the tool started
    worker_state,     \* [w \in Workers -> "idle" | "running" | "stopping" | "reaped"]
    worker_term,      \* [w \in Workers -> "obeys" | "ignores"]
    grace_expired,    \* [w \in Workers -> BOOLEAN]
    next_cli,         \* "waiting" | "acquired"
    helper,           \* "none" | "holds": a process that keeps the output of an ended command open
    lock_free,        \* the lock of the baseline is free
    baseline,         \* "old" | "new"
    report,           \* "none" | "given"
    finished,         \* the campaign was over (history)
    signal_in_time    \* a signal came before the last check before the rename (history)

others == <<helper, lock_free, baseline, report, finished, signal_in_time>>
vars == <<cli, interrupts, first_signal, ignored, worker_state, worker_term, grace_expired, next_cli, helper, lock_free, baseline, report, finished, signal_in_time>>

Signals == {"sigint", "sigterm", "sighup", "sigquit"}
\* Only these keep an inherited "ignored": SIGINT and SIGTERM are always handled.
MayStayIgnored == {"sighup", "sigquit"}

ActiveWorkers == {w \in Workers : worker_state[w] \in {"running", "stopping"}}
LockHolders == (IF cli # "exited" THEN {"cli"} ELSE {}) \union ActiveWorkers

Init ==
    /\ cli = "reading"
    /\ helper \in {"none", "holds"}
    /\ lock_free \in BOOLEAN
    /\ baseline = "old"
    /\ report = "none"
    /\ finished = FALSE
    /\ signal_in_time = FALSE
    /\ interrupts = 0
    /\ first_signal = "none"
    /\ ignored \in SUBSET MayStayIgnored
    /\ worker_state = [w \in Workers |-> "idle"]
    /\ worker_term \in [Workers -> {"obeys", "ignores"}]
    /\ grace_expired = [w \in Workers |-> FALSE]
    /\ next_cli = "waiting"

\* Start a new worker only while scheduling and before any interrupt.
StartWorker(w) ==
    /\ cli = "scheduling"
    /\ interrupts = 0
    /\ worker_state[w] = "idle"
    /\ worker_state' = [worker_state EXCEPT ![w] = "running"]
    /\ UNCHANGED <<cli, interrupts, first_signal, ignored, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED others

\* A worker finishes naturally while running.
WorkerNaturalExit(w) ==
    /\ worker_state[w] = "running"
    /\ worker_state' = [worker_state EXCEPT ![w] = "reaped"]
    /\ UNCHANGED <<cli, interrupts, first_signal, ignored, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED others

\* Receive the first handled signal: record first_signal, stop scheduling and enter
\* draining. While the output of an ended command is read, only a wait that watches
\* for signals acts on it; after the campaign, the baseline acts on it (SkipBaseline).
FirstSignal(sig) ==
    /\ sig \in Signals \ ignored
    /\ cli \in {"reading", "scheduling", "finishing", "renaming"}
    /\ interrupts = 0
    /\ interrupts' = 1
    /\ first_signal' = sig
    /\ cli' = CASE cli = "scheduling" -> "draining"
                 [] cli = "reading" /\ BoundedJoin -> "draining"
                 [] OTHER -> cli
    /\ UNCHANGED <<ignored, worker_state, worker_term, grace_expired, next_cli>>
    /\ signal_in_time' = (cli # "renaming")
    /\ UNCHANGED <<helper, lock_free, baseline, report, finished>>

\* The output of the ended command ends: the campaign starts.
OutputEnds ==
    /\ cli = "reading"
    /\ helper = "none"
    /\ interrupts = 0
    /\ cli' = "scheduling"
    /\ UNCHANGED <<interrupts, first_signal, ignored, worker_state, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED others

\* The grace for the output is over: the command fails, and the run with it.
OutputAbandoned ==
    /\ cli = "reading"
    /\ BoundedJoin
    /\ helper = "holds"
    /\ cli' = "exited"
    /\ UNCHANGED <<interrupts, first_signal, ignored, worker_state, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED others

\* Another writer of a baseline lets its lock go.
LockReleased ==
    /\ ~lock_free
    /\ lock_free' = TRUE
    /\ UNCHANGED <<cli, interrupts, first_signal, ignored, worker_state, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED <<helper, baseline, report, finished, signal_in_time>>

\* With the lock, and no signal at the last check before the rename.
WriteBaseline ==
    /\ cli = "finishing"
    /\ lock_free
    /\ interrupts = 0
    /\ cli' = "renaming"
    /\ UNCHANGED <<interrupts, first_signal, ignored, worker_state, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED others

\* The rename, which a signal that came after the check no longer stops.
Rename ==
    /\ cli = "renaming"
    /\ baseline' = "new"
    /\ report' = "given"
    /\ cli' = "exited"
    /\ UNCHANGED <<interrupts, first_signal, ignored, worker_state, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED <<helper, lock_free, finished, signal_in_time>>

\* A signal while the baseline waits for its lock (or before its rename).
SkipBaseline ==
    /\ cli = "finishing"
    /\ interrupts > 0
    /\ report' = IF KeepReport THEN "given" ELSE "none"
    /\ cli' = "exited"
    /\ UNCHANGED <<interrupts, first_signal, ignored, worker_state, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED <<helper, lock_free, baseline, finished, signal_in_time>>

\* Receive a second handled signal while draining: escalate immediately to SIGKILL
\* without overwriting first_signal.
SecondSignal(sig) ==
    /\ sig \in Signals \ ignored
    /\ cli = "draining"
    /\ interrupts = 1
    /\ interrupts' = 2
    /\ UNCHANGED <<cli, first_signal, ignored, worker_state, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED others

\* During draining, send SIGTERM to an active running worker.
SendSigterm(w) ==
    /\ cli = "draining"
    /\ worker_state[w] = "running"
    /\ worker_state' = [worker_state EXCEPT ![w] = "stopping"]
    /\ UNCHANGED <<cli, interrupts, first_signal, ignored, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED others

\* A worker that obeys SIGTERM exits and is reaped during the grace period.
WorkerReapedAfterSigterm(w) ==
    /\ cli = "draining"
    /\ worker_state[w] = "stopping"
    /\ worker_term[w] = "obeys"
    /\ worker_state' = [worker_state EXCEPT ![w] = "reaped"]
    /\ UNCHANGED <<cli, interrupts, first_signal, ignored, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED others

\* Bounded grace period expires for a worker still stopping.
GraceExpires(w) ==
    /\ cli = "draining"
    /\ worker_state[w] = "stopping"
    /\ ~grace_expired[w]
    /\ grace_expired' = [grace_expired EXCEPT ![w] = TRUE]
    /\ UNCHANGED <<cli, interrupts, first_signal, ignored, worker_state, worker_term, next_cli>>
    /\ UNCHANGED others

\* Send SIGKILL and reap when grace expired or a second signal forced immediate kill.
SendSigkillAndReap(w) ==
    /\ cli = "draining"
    /\ ( (worker_state[w] = "stopping" /\ grace_expired[w])
         \/ (worker_state[w] \in {"running", "stopping"} /\ interrupts >= 2) )
    /\ worker_state' = [worker_state EXCEPT ![w] = "reaped"]
    /\ UNCHANGED <<cli, interrupts, first_signal, ignored, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED others

\* CLI exits only after every active worker has been reaped.
CliExit ==
    /\ cli = "draining"
    /\ ActiveWorkers = {}
    /\ cli' = "exited"
    /\ UNCHANGED <<interrupts, first_signal, ignored, worker_state, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED others

\* Follow-on CLI acquires the work directory lock only when no lock holder remains.
NextCliAcquire ==
    /\ next_cli = "waiting"
    /\ LockHolders = {}
    /\ next_cli' = "acquired"
    /\ UNCHANGED <<cli, interrupts, first_signal, ignored, worker_state, worker_term, grace_expired>>
    /\ UNCHANGED others

\* Normal completion of the campaign when all workers finished without an interrupt:
\* the report and the baseline are what is left.
CliNormalExit ==
    /\ cli = "scheduling"
    /\ \A w \in Workers : worker_state[w] = "reaped"
    /\ cli' = "finishing"
    /\ finished' = TRUE
    /\ UNCHANGED <<interrupts, first_signal, ignored, worker_state, worker_term, grace_expired, next_cli>>
    /\ UNCHANGED <<helper, lock_free, baseline, report, signal_in_time>>

\* Terminal stuttering once follow-on CLI acquired the lock.
Done ==
    /\ next_cli = "acquired"
    /\ UNCHANGED vars

Next ==
    \/ \E w \in Workers : StartWorker(w)
    \/ \E w \in Workers : WorkerNaturalExit(w)
    \/ \E sig \in Signals : FirstSignal(sig)
    \/ \E sig \in Signals : SecondSignal(sig)
    \/ \E w \in Workers : SendSigterm(w)
    \/ \E w \in Workers : WorkerReapedAfterSigterm(w)
    \/ \E w \in Workers : GraceExpires(w)
    \/ \E w \in Workers : SendSigkillAndReap(w)
    \/ CliExit
    \/ CliNormalExit
    \/ NextCliAcquire
    \/ OutputEnds
    \/ OutputAbandoned
    \/ LockReleased
    \/ WriteBaseline
    \/ Rename
    \/ SkipBaseline
    \/ Done

Fairness ==
    /\ \A w \in Workers : WF_vars(SendSigterm(w))
    /\ \A w \in Workers : WF_vars(WorkerReapedAfterSigterm(w))
    /\ \A w \in Workers : WF_vars(GraceExpires(w))
    /\ \A w \in Workers : WF_vars(SendSigkillAndReap(w))
    /\ WF_vars(CliExit)
    /\ WF_vars(NextCliAcquire)
    /\ WF_vars(OutputEnds)
    /\ WF_vars(OutputAbandoned)
    /\ WF_vars(LockReleased)
    /\ WF_vars(WriteBaseline)
    /\ WF_vars(Rename)
    /\ WF_vars(SkipBaseline)
    /\ WF_vars(CliNormalExit)
    \* A worker ends at the latest at its timeout, and every mutant gets its worker.
    /\ \A w \in Workers : WF_vars(WorkerNaturalExit(w))
    /\ \A w \in Workers : WF_vars(StartWorker(w))

Spec == Init /\ [][Next]_vars /\ Fairness

TypeOK ==
    /\ cli \in {"reading", "scheduling", "draining", "finishing", "renaming", "exited"}
    /\ helper \in {"none", "holds"}
    /\ lock_free \in BOOLEAN
    /\ baseline \in {"old", "new"}
    /\ report \in {"none", "given"}
    /\ finished \in BOOLEAN
    /\ signal_in_time \in BOOLEAN
    /\ interrupts \in 0..2
    /\ first_signal \in {"none"} \cup Signals
    /\ ignored \subseteq MayStayIgnored
    /\ worker_state \in [Workers -> {"idle", "running", "stopping", "reaped"}]
    /\ worker_term \in [Workers -> {"obeys", "ignores"}]
    /\ grace_expired \in [Workers -> BOOLEAN]
    /\ next_cli \in {"waiting", "acquired"}

\* Safety: first_signal is set iff at least one interrupt signal was received.
FirstSignalRecorded ==
    (interrupts = 0 <=> first_signal = "none")

\* Safety: a signal that was ignored at startup is never taken for an interrupt.
IgnoredStaysIgnored ==
    first_signal \notin ignored

\* Safety: CLI never exits while any worker is still running or stopping.
NoOrphanedWorkers ==
    cli = "exited" => ActiveWorkers = {}

\* Safety: Next CLI cannot acquire the work lock while CLI or any worker holds it.
MutualExclusion ==
    next_cli = "acquired" => LockHolders = {}

\* Safety: No worker can remain active while follow-on CLI owns the work directory.
NoLiveWorkerDuringFollowOn ==
    next_cli = "acquired" => ActiveWorkers = {}

\* Safety: a signal that came before the last check before the rename leaves the
\* baseline as it was; one that comes after it does not stop the rename.
BaselineOnlyIfNoSignalWasSeen ==
    signal_in_time => baseline = "old"

\* Not so (TLC finds the signal between the check and the rename): the baseline is
\* replaced only by a run that no signal stopped.
BaselineOnlyWithoutSignal ==
    baseline = "new" => interrupts = 0

\* Safety: a campaign that finished gives its report, whatever came while the
\* baseline waited.
ReportOfAFinishedCampaign ==
    (cli = "exited" /\ finished) => report = "given"

\* Liveness: the run ends, whatever a helper does with the output it holds.
EventuallyEnds ==
    <>(cli = "exited")

\* Liveness: Once interrupted, CLI eventually reaps all workers, exits, and follow-on acquires lock.
EventuallyReapedAndAcquirable ==
    (interrupts > 0) ~> (cli = "exited" /\ ActiveWorkers = {} /\ next_cli = "acquired")

=============================================================================
