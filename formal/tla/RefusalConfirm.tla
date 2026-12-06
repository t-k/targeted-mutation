---------------------------- MODULE RefusalConfirm ----------------------------
(* A build of a mutant that the compiler refused makes the mutant unviable: a  *)
(* verdict, checkpointed, and the run may exit 0. A proc macro that reaches    *)
(* outside the build (an online `sqlx::query!` and its database) reports a     *)
(* failure there through `compile_error!` at its call in the workspace, with   *)
(* no rustc error code, as if the code were wrong. src/driver/cargo.rs         *)
(* (`ChangedSources::build_confirming`, `uncoded_refusal`).                    *)
(*                                                                            *)
(* A refusal that rests only on errors without a code is confirmed: the code   *)
(* without the change is built, and it must build; the change is built again, *)
(* and it must be refused with the same errors. If the code without the change *)
(* gives the same errors, they are the environment's: the mutant is not        *)
(* evaluated (`failed`), and those errors are remembered so that a refusal    *)
(* resting on them again is `failed` at once.                                 *)
(*                                                                            *)
(* The environment (`down`) may change between any two builds, `MaxFlaps`     *)
(* times in all; it is up when the run starts (the baseline built). A mutant  *)
(* in `Genuine` is refused by the compiler with its own error ("change"); the *)
(* environment, when down, gives its error ("environment") at every build.     *)
(*                                                                            *)
(* What TLC finds:                                                            *)
(*  - `Confirm = FALSE` (0.26.0 before the fix): one outage makes a mutant     *)
(*    unviable (`Sound` fails with `MaxFlaps = 1`).                           *)
(*  - `Again = FALSE` (only the code without the change is built): an outage *)
(*    that ends between the two builds does (`Sound`, `MaxFlaps = 2`).        *)
(*  - with both, an outage that comes, goes and comes again exactly between   *)
(*    the three builds still does (`Sound` fails with `MaxFlaps = 3`): the    *)
(*    residual risk, which `Bounded` keeps to one mutant for the first three *)
(*    changes and one for every two after them (the next mutant may start in *)
(*    the outage the last one ended in).                                      *)
(*  - `CacheChange = TRUE` (remembering errors confirmed to be the change's): *)
(*    after one such flicker every later outage makes mutants unviable       *)
(*    (`Bounded` fails with `MaxFlaps = 3`).                                  *)
EXTENDS Naturals, FiniteSets

CONSTANTS Mutants,      \* the mutants, judged one after the other
          Genuine,      \* the mutants the compiler refuses with an error without a code
          MaxFlaps,     \* how often the environment may change
          Confirm,      \* a refusal without a code is confirmed
          Again,        \* the confirmation builds the change again
          CacheChange   \* an error confirmed to be the change's is remembered

ASSUME Genuine \subseteq Mutants

Errors == {"change", "environment"}

VARIABLES down,      \* the environment is failing
          flaps,     \* how often it changed
          todo,      \* the mutants not judged yet
          cur,       \* the mutant being judged
          step,      \* "pick" | "unchanged" | "again"
          first,     \* the error of the first build of `cur`
          verdict,   \* [Mutants -> "none" | "refused" | "failed" | "built"]
          env,       \* the errors remembered as the environment's
          change,    \* the errors remembered as the change's (CacheChange)
          confirms   \* builds run to confirm refusals

vars == <<down, flaps, todo, cur, step, first, verdict, env, change, confirms>>

\* What a build gives: an error, or "built". The environment's error comes first.
Build(m, withChange) ==
    IF down THEN "environment"
    ELSE IF withChange /\ m \in Genuine THEN "change"
    ELSE "built"

Init == /\ down = FALSE
        /\ flaps = 0
        /\ todo = Mutants
        /\ cur = CHOOSE m \in Mutants : TRUE
        /\ step = "pick"
        /\ first = "built"
        /\ verdict = [m \in Mutants |-> "none"]
        /\ env = {}
        /\ change = {}
        /\ confirms = 0

Flap == /\ flaps < MaxFlaps
        /\ down' = ~down
        /\ flaps' = flaps + 1
        /\ UNCHANGED <<todo, cur, step, first, verdict, env, change, confirms>>

Judge(m, v) == verdict' = [verdict EXCEPT ![m] = v]

\* The first build of a mutant.
Start == /\ step = "pick"
         /\ \E m \in todo :
              LET r == Build(m, TRUE) IN
              /\ cur' = m
              /\ todo' = todo \ {m}
              /\ first' = r
              /\ IF r = "built" THEN Judge(m, "built") /\ step' = "pick"
                 ELSE IF r \in env THEN Judge(m, "failed") /\ step' = "pick"
                 ELSE IF ~Confirm \/ r \in change THEN Judge(m, "refused") /\ step' = "pick"
                 ELSE UNCHANGED verdict /\ step' = "unchanged"
         /\ UNCHANGED <<down, flaps, env, change, confirms>>

\* The code without the change.
Unchanged == /\ step = "unchanged"
             /\ LET r == Build(cur, FALSE) IN
                IF r # "built" THEN
                    /\ Judge(cur, "failed")
                    /\ env' = IF r = first THEN env \cup {r} ELSE env
                    /\ step' = "pick"
                ELSE IF ~Again THEN
                    /\ Judge(cur, "refused")
                    /\ UNCHANGED env
                    /\ step' = "pick"
                ELSE
                    /\ UNCHANGED <<verdict, env>>
                    /\ step' = "again"
             /\ confirms' = confirms + 1
             /\ UNCHANGED <<down, flaps, todo, cur, first, change>>

\* The change once more.
ChangeAgain == /\ step = "again"
               /\ LET r == Build(cur, TRUE) IN
                  IF r = "built" THEN Judge(cur, "built") /\ UNCHANGED change
                  ELSE IF r = first THEN
                      /\ Judge(cur, "refused")
                      /\ change' = IF CacheChange THEN change \cup {r} ELSE change
                  ELSE Judge(cur, "failed") /\ UNCHANGED change
               /\ step' = "pick"
               /\ confirms' = confirms + 1
               /\ UNCHANGED <<down, flaps, todo, cur, first, env>>

Done == step = "pick" /\ todo = {} /\ UNCHANGED vars

Next == Flap \/ Start \/ Unchanged \/ ChangeAgain \/ Done
Spec == Init /\ [][Next]_vars

TypeOK == /\ down \in BOOLEAN
          /\ step \in {"pick", "unchanged", "again"}
          /\ verdict \in [Mutants -> {"none", "refused", "failed", "built"}]
          /\ env \subseteq Errors /\ change \subseteq Errors

Misjudged == {m \in Mutants : verdict[m] = "refused" /\ m \notin Genuine}

\* No mutant is unviable that the compiler did not refuse.
Sound == Misjudged = {}

\* An outage needs to come, go and come again within one mutant's confirmation (three
\* changes of the environment) to make that one mutant unviable. The next mutant may
\* start in the outage the last one ended in: two more changes (go, come again) for
\* each one after the first.
Bounded == Misjudged = {} \/ 2 * Cardinality(Misjudged) + 1 <= flaps

\* An error the environment gave is not taken for a refusal later.
EnvironmentNeverRefuses == env \cap change = {}

\* The cost: two builds per confirmation, and a refusal resting on the environment's
\* remembered error needs none.
Cost == confirms <= 2 * (Cardinality(Genuine) + 1 + flaps)
=============================================================================
