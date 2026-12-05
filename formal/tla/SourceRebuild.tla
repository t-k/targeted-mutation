---------------------------- MODULE SourceRebuild ----------------------------
(* A verdict on a source mutant is only taken from a binary that was built    *)
(* from that mutant. src/driver/cargo.rs (`advance_past`, `ChangedSources`)   *)
(* and the build-and-judge paths of src/driver/mod.rs.                        *)
(*                                                                            *)
(* The tool writes a mutant into a file, runs `cargo test --no-run`, runs the *)
(* tests, writes the original back, and goes on to the next mutant. Cargo     *)
(* compiles a unit again only if the file is strictly newer than the start of *)
(* the unit's last compilation, as the filesystem recorded both, and ends     *)
(* with success whether it compiled or not. A file written in the same second *)
(* as that start (a filesystem that keeps whole seconds), or after the clock  *)
(* was set back, is not newer: the tests then run the binary of the mutant    *)
(* before, or of the original.                                                *)
(*                                                                            *)
(* Two things together keep a verdict from such a binary:                     *)
(*  - every write gives the file a time later than every build the tool has   *)
(*    seen (`advance_past`); this is what makes cargo compile, but it cannot  *)
(*    be relied on (`Adverse`: the time could not be moved far enough);       *)
(*  - after a successful build the tool reads which units cargo compiled      *)
(*    (`fresh`). If a unit that compiles a changed file was reused, the file  *)
(*    is made newer than that unit's outputs and the build is run once more.  *)
(*    If the unit is still reused, no verdict is taken (`Unable`).            *)
(*                                                                            *)
(* The same holds on every path whose build a verdict is taken from (`Paths`):*)
(* a source mutant, a witness, a change undone by `--since` (alone, a file's  *)
(* together, all files' together) and the tests as they were. The units that *)
(* are checked are those of every target that compiles the file, of whatever *)
(* package (`Watched`). A build stopped at its limit produced no binary: it   *)
(* is no verdict (`Stop`), and its text stays to be compiled.                 *)
(*                                                                            *)
(* What the tool was before the fixes, each found by TLC:                     *)
(*  - `CheckedPaths = {}`: no check at all (VerdictFromOwnBuild fails);       *)
(*  - `CheckedPaths` without "revert" or "earlier": the `--since` reversions  *)
(*    and the earlier tests built without the check (VerdictFromOwnBuild);    *)
(*  - `Watched` without the unit of another package (`--also-test` through   *)
(*    `#[path]`): that unit's reused binary is judged (VerdictFromOwnBuild);  *)
(*  - `StopIsVerdict = TRUE`: a stopped build counted as a timed-out, killed  *)
(*    mutant (VerdictFromOwnBuild or VerdictsFromTests fails).                *)
EXTENDS Naturals, FiniteSets

CONSTANTS Units,        \* the compilations that read the file (library, its unit tests, another package's)
          Watched,      \* the units whose `fresh` flag the tool reads
          Paths,        \* the paths whose builds a verdict is taken from
          CheckedPaths, \* the paths that check `fresh` before they take a verdict
          StopIsVerdict,\* a build stopped at its limit is taken as a verdict (timed out)
          MaxWrites,    \* how many times the file's text changes
          Adverse       \* a write or a forced time may fail to make the file newer for a unit

ASSUME Watched \subseteq Units /\ CheckedPaths \subseteq Paths

VARIABLES text,       \* the text on disk, by number (0: the original, built by the baseline)
          holds,      \* [Units -> the text that the unit's last compilation read]
          newer,      \* [Units -> cargo sees the file as newer than the unit's last compilation]
          pending,    \* the text changed since a build was seen to compile it
          stage,      \* "edit" | "built" | "retried"
          path,       \* the path of the build that is being judged
          compiled,   \* the units that the builds of this attempt compiled
          verdicts,   \* <<text, holds, how>> for every verdict taken ("tests" | "stopped")
          unable,     \* attempts that no verdict was taken from: still reused after the retry
          stopped     \* attempts that no verdict was taken from: stopped at the limit

vars == <<text, holds, newer, pending, stage, path, compiled, verdicts, unable, stopped>>

Init == /\ text = 0
        /\ holds = [u \in Units |-> 0]
        /\ newer = [u \in Units |-> FALSE]
        /\ pending = FALSE
        /\ stage = "edit"
        /\ path = CHOOSE p \in Paths : TRUE
        /\ compiled = {}
        /\ verdicts = {}
        /\ unable = 0
        /\ stopped = 0

\* What the file's time may be for cargo after the tool tried to make it newer for the
\* units in `for`: newer for each of them, unless that failed for some (Adverse).
Moved(for) ==
    {f \in [Units -> BOOLEAN] :
        \A u \in Units :
            IF u \in for THEN f[u] \/ (Adverse /\ f[u] = newer[u])
                         ELSE f[u] = newer[u]}

\* The tool writes another text: a mutant, or the original back. Several writes may
\* come before a build (the original back, then the next mutant).
Write == /\ stage = "edit"
         /\ text < MaxWrites
         /\ text' = text + 1
         /\ pending' = TRUE
         /\ newer' \in Moved(Units)
         /\ UNCHANGED <<holds, stage, path, compiled, verdicts, unable, stopped>>

\* Cargo compiles the units for which the file is newer, and reuses the others.
Compile == /\ holds' = [u \in Units |-> IF newer[u] THEN text ELSE holds[u]]
           /\ newer' = [u \in Units |-> FALSE]
           /\ compiled' = compiled \cup {u \in Units : newer[u]}

\* A build that ends with success, on one of the paths.
Build == /\ stage = "edit"
         /\ Compile
         /\ stage' = "built"
         /\ path' \in Paths
         /\ UNCHANGED <<text, pending, verdicts, unable, stopped>>

\* A build that the compiler refuses or that fails: nothing is compiled into the units,
\* and no verdict is taken from a binary. The file stays as it is for cargo.
BuildWithoutBinary == /\ stage = "edit"
                      /\ UNCHANGED vars

\* A build stopped at its limit: the units it finished hold the text, the others do
\* not, and there is no binary to run. The tool counts the attempt as not evaluated
\* (and keeps no checkpoint of it); the text stays to be compiled by the next build.
Stop == /\ stage = "edit"
        /\ \E done \in SUBSET {u \in Units : newer[u]} :
              /\ holds' = [u \in Units |-> IF u \in done THEN text ELSE holds[u]]
              /\ newer' = [u \in Units |-> IF u \in done THEN FALSE ELSE newer[u]]
        /\ IF StopIsVerdict
              THEN /\ verdicts' = verdicts \cup {<<text, holds', "stopped">>}
                   /\ pending' = FALSE
                   /\ UNCHANGED stopped
              ELSE /\ stopped' = stopped + 1
                   /\ UNCHANGED <<pending, verdicts>>
        /\ compiled' = {}
        /\ UNCHANGED <<text, stage, path, unable>>

\* A changed text that some watched unit did not compile in the builds of this attempt.
Reused == pending /\ ~(Watched \subseteq compiled)

Checked == path \in CheckedPaths

TakeVerdict == /\ verdicts' = verdicts \cup {<<text, holds, "tests">>}
               /\ pending' = FALSE
               /\ compiled' = {}
               /\ stage' = "edit"
               /\ UNCHANGED <<text, holds, newer, path, unable, stopped>>

\* After the first build: a verdict, or the file is made newer than the outputs of the
\* units that were reused and the build is run once more.
Judge == /\ stage = "built"
         /\ ~(Checked /\ Reused)
         /\ TakeVerdict

Retry == /\ stage = "built"
         /\ Checked /\ Reused
         /\ \E f \in Moved(Watched \ compiled) :
               /\ holds' = [u \in Units |-> IF f[u] THEN text ELSE holds[u]]
               /\ compiled' = compiled \cup {u \in Units : f[u]}
         /\ newer' = [u \in Units |-> FALSE]
         /\ stage' = "retried"
         /\ UNCHANGED <<text, pending, path, verdicts, unable, stopped>>

\* After the second build: a verdict only if every unit has compiled the text by now.
JudgeRetried == /\ stage = "retried"
                /\ ~Reused
                /\ TakeVerdict

GiveUp == /\ stage = "retried"
          /\ Reused
          /\ unable' = unable + 1
          /\ compiled' = {}
          /\ stage' = "edit"
          /\ UNCHANGED <<text, holds, newer, pending, path, verdicts, stopped>>

Next == Write \/ Build \/ BuildWithoutBinary \/ Stop \/ Judge \/ Retry \/ JudgeRetried \/ GiveUp

Spec == Init /\ [][Next]_vars

TypeOK == /\ text \in 0..MaxWrites
          /\ holds \in [Units -> 0..MaxWrites]
          /\ newer \in [Units -> BOOLEAN]
          /\ pending \in BOOLEAN
          /\ stage \in {"edit", "built", "retried"}
          /\ path \in Paths
          /\ compiled \subseteq Units
          /\ unable \in Nat
          /\ stopped \in Nat

\* Keeps the state space finite: only `unable` grows without a bound of its own.
Bounded == unable <= 3 /\ stopped <= 2

\* Every verdict is on the binary of the text it is about: each unit holds that text.
VerdictFromOwnBuild ==
    \A v \in verdicts : \A u \in Units : v[2][u] = v[1]

\* Every verdict is of tests that ran: a build that did not end gives none.
VerdictsFromTests == \A v \in verdicts : v[3] = "tests"

\* Where the file's time can always be moved, the check costs no verdict.
NothingLostWithoutNeed == ~Adverse => unable = 0

\* What the tool believes: with nothing pending, every unit holds the text on disk.
SettledMeansBuilt ==
    (Checked /\ ~pending /\ stage = "edit") => \A u \in Units : holds[u] = text
=============================================================================
