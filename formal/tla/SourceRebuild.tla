---------------------------- MODULE SourceRebuild ----------------------------
(* A verdict on a source mutant is only taken from a binary that was built    *)
(* from that mutant. src/driver/cargo.rs (`advance_past`, `ChangedSources`)   *)
(* and the build-and-judge loops of src/driver/mod.rs.                        *)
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
(* `Checked = FALSE` is the tool before the fix: TLC then finds the mutant    *)
(* that is judged by the binary of another (VerdictFromOwnBuild fails).       *)
EXTENDS Naturals, FiniteSets

CONSTANTS Units,      \* the compilations that read the file (library, its unit tests)
          MaxWrites,  \* how many times the file's text changes
          Adverse,    \* a write or a forced time may fail to make the file newer for a unit
          Checked     \* the tool checks `fresh` before it takes a verdict

VARIABLES text,       \* the text on disk, by number (0: the original, built by the baseline)
          holds,      \* [Units -> the text that the unit's last compilation read]
          newer,      \* [Units -> cargo sees the file as newer than the unit's last compilation]
          pending,    \* the text changed since a build was seen to compile it
          stage,      \* "edit" | "built" | "retried"
          compiled,   \* the units that the builds of this attempt compiled
          verdicts,   \* <<text, holds>> for every verdict taken
          unable      \* attempts that no verdict was taken from

vars == <<text, holds, newer, pending, stage, compiled, verdicts, unable>>

Init == /\ text = 0
        /\ holds = [u \in Units |-> 0]
        /\ newer = [u \in Units |-> FALSE]
        /\ pending = FALSE
        /\ stage = "edit"
        /\ compiled = {}
        /\ verdicts = {}
        /\ unable = 0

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
         /\ UNCHANGED <<holds, stage, compiled, verdicts, unable>>

\* Cargo compiles the units for which the file is newer, and reuses the others.
Compile == /\ holds' = [u \in Units |-> IF newer[u] THEN text ELSE holds[u]]
           /\ newer' = [u \in Units |-> FALSE]
           /\ compiled' = compiled \cup {u \in Units : newer[u]}

\* A build that ends with success.
Build == /\ stage = "edit"
         /\ Compile
         /\ stage' = "built"
         /\ UNCHANGED <<text, pending, verdicts, unable>>

\* A build that the compiler refuses or that fails: nothing is compiled into the units,
\* and no verdict is taken from a binary. The file stays as it is for cargo.
BuildWithoutBinary == /\ stage = "edit"
                      /\ UNCHANGED vars

\* A changed text that some unit did not compile in the builds of this attempt.
Reused == pending /\ compiled # Units

TakeVerdict == /\ verdicts' = verdicts \cup {<<text, holds>>}
               /\ pending' = FALSE
               /\ compiled' = {}
               /\ stage' = "edit"
               /\ UNCHANGED <<text, holds, newer, unable>>

\* After the first build: a verdict, or the file is made newer than the outputs of the
\* units that were reused and the build is run once more.
Judge == /\ stage = "built"
         /\ ~(Checked /\ Reused)
         /\ TakeVerdict

Retry == /\ stage = "built"
         /\ Checked /\ Reused
         /\ \E f \in Moved(Units \ compiled) :
               /\ holds' = [u \in Units |-> IF f[u] THEN text ELSE holds[u]]
               /\ compiled' = compiled \cup {u \in Units : f[u]}
         /\ newer' = [u \in Units |-> FALSE]
         /\ stage' = "retried"
         /\ UNCHANGED <<text, pending, verdicts, unable>>

\* After the second build: a verdict only if every unit has compiled the text by now.
JudgeRetried == /\ stage = "retried"
                /\ ~Reused
                /\ TakeVerdict

GiveUp == /\ stage = "retried"
          /\ Reused
          /\ unable' = unable + 1
          /\ compiled' = {}
          /\ stage' = "edit"
          /\ UNCHANGED <<text, holds, newer, pending, verdicts>>

Next == Write \/ Build \/ BuildWithoutBinary \/ Judge \/ Retry \/ JudgeRetried \/ GiveUp

Spec == Init /\ [][Next]_vars

TypeOK == /\ text \in 0..MaxWrites
          /\ holds \in [Units -> 0..MaxWrites]
          /\ newer \in [Units -> BOOLEAN]
          /\ pending \in BOOLEAN
          /\ stage \in {"edit", "built", "retried"}
          /\ compiled \subseteq Units
          /\ unable \in Nat

\* Keeps the state space finite: only `unable` grows without a bound of its own.
Bounded == unable <= 3

\* Every verdict is on the binary of the text it is about: each unit holds that text.
VerdictFromOwnBuild ==
    \A v \in verdicts : \A u \in Units : v[2][u] = v[1]

\* Where the file's time can always be moved, the check costs no verdict.
NothingLostWithoutNeed == ~Adverse => unable = 0

\* What the tool believes: with nothing pending, every unit holds the text on disk.
SettledMeansBuilt ==
    (Checked /\ ~pending /\ stage = "edit") => \A u \in Units : holds[u] = text
=============================================================================
