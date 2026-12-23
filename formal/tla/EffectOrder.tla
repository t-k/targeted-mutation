---------------------------- MODULE EffectOrder ----------------------------
\* Which tests of a surviving mutant are recorded, and when it is over (driver/effects.rs).
\*
\* The tests of a binary are recorded in parts, quick ones first, and the parts of all
\* binaries in any order that keeps those of one binary in theirs. The first part that
\* shows an effect ends it. Each part is recorded together with the ones before it, so that
\* the last run of a binary is the run of all its tests, and that one has the last word.
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS Binaries, Parts, Bug

\* What recording the tests of a part comes to. "bare": the tests do nothing else that is
\* recorded, so that the trace is empty unless other tests are in the same run.
Kinds == {"effect", "nothing", "bare", "fails"}

VARIABLES kind, next, recorded, missing, verdict
vars == <<kind, next, recorded, missing, verdict>>

All == Binaries \X (1..Parts)

Init ==
    /\ kind \in [All -> Kinds]
    /\ next = [b \in Binaries |-> 1]
    /\ recorded = {}
    /\ missing = FALSE
    /\ verdict = "none"

\* What a run of these parts of `b` comes to: one that fails spoils the trace of all.
Outcome(b, parts) ==
    LET kinds == {kind[<<b, p>>] : p \in parts} IN
    IF "fails" \in kinds THEN "missing"
    ELSE IF "effect" \in kinds THEN "effect"
    ELSE IF kinds = {"bare"} THEN "missing"
    ELSE "nothing"

Record(b) ==
    /\ verdict = "none"
    /\ next[b] <= Parts
    /\ LET last == next[b] = Parts
           parts == IF Bug = "forgets_earlier" THEN {next[b]} ELSE 1..next[b]
           outcome == Outcome(b, parts)
       IN
       /\ next' = [next EXCEPT ![b] = @ + 1]
       /\ recorded' = recorded \cup {<<b, p>> : p \in parts}
       /\ missing' = (missing \/ (outcome = "missing" /\ (last \/ Bug = "part_decides")))
       /\ verdict' = IF outcome = "effect" THEN "effect"
                     ELSE IF Bug = "quick_decides" THEN "nothing"
                     ELSE IF Bug = "part_decides" /\ outcome = "missing" THEN "missing"
                     ELSE "none"
    /\ UNCHANGED kind

Finish ==
    /\ verdict = "none"
    /\ \A b \in Binaries : next[b] > Parts
    /\ verdict' = IF missing THEN "missing" ELSE "nothing"
    /\ UNCHANGED <<kind, next, recorded, missing>>

Done == verdict # "none" /\ UNCHANGED vars
Next == (\E b \in Binaries : Record(b)) \/ Finish \/ Done
Spec == Init /\ [][Next]_vars /\ WF_vars(Next)

TypeOK ==
    /\ kind \in [All -> Kinds]
    /\ next \in [Binaries -> 1..(Parts + 1)]
    /\ recorded \subseteq All
    /\ missing \in BOOLEAN
    /\ verdict \in {"none", "effect", "nothing", "missing"}

\* What one run of all tests of each binary would come to.
Whole(b) == Outcome(b, 1..Parts)

\* No effect that recording everything at once would show is passed over.
NoEffectLost == verdict \in {"nothing", "missing"} => \A b \in Binaries : Whole(b) # "effect"
\* "It changes nothing" is said after every test was recorded and compared.
NothingIsSaidOfAll ==
    verdict = "nothing" => recorded = All /\ \A b \in Binaries : Whole(b) = "nothing"
\* "Not known" is said only where recording everything at once would not know either.
MissingOnlyIfWhole == verdict = "missing" => \E b \in Binaries : Whole(b) = "missing"
Ends == <>(verdict # "none")
=============================================================================
