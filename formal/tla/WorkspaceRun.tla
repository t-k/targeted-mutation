--------------------------- MODULE WorkspaceRun ----------------------------
(***************************************************************************)
(* The members of a workspace run, one after the other.  A member gives a  *)
(* report (with or without gaps), fails, or has nothing to run: no lib or  *)
(* bin target, or no test binary.  Such a member is left out of a run of   *)
(* the whole workspace and does not decide its exit code, unless every     *)
(* member is one.  LeftOutFails is the defect: it counts as a failure, and *)
(* the gaps of the others are hidden behind exit 1. GapsFirst restores    *)
(* the old precedence of a gap over a member that ran no mutants.         *)
(***************************************************************************)
CONSTANTS Members, LeftOutFails, GapsFirst
VARIABLES remaining, clean, gaps, incomplete, failures, leftOut, active, exit
vars == <<remaining, clean, gaps, incomplete, failures, leftOut, active, exit>>

NoMember == "idle"
Running == 99
reports == clean \cup gaps \cup incomplete
done == reports \cup failures \cup leftOut

Init ==
    /\ remaining = Members
    /\ clean = {}
    /\ gaps = {}
    /\ incomplete = {}
    /\ failures = {}
    /\ leftOut = {}
    /\ active = NoMember
    /\ exit = Running

Start ==
    /\ active = NoMember
    /\ \E member \in remaining:
        /\ active' = member
        /\ remaining' = remaining \ {member}
    /\ UNCHANGED <<clean, gaps, incomplete, failures, leftOut, exit>>

Finish ==
    /\ active \in Members
    /\ \/ /\ clean' = clean \cup {active}
          /\ UNCHANGED <<gaps, incomplete, failures, leftOut>>
       \/ /\ gaps' = gaps \cup {active}
          /\ UNCHANGED <<clean, incomplete, failures, leftOut>>
       \/ /\ incomplete' = incomplete \cup {active}
          /\ UNCHANGED <<clean, gaps, failures, leftOut>>
       \/ /\ failures' = failures \cup {active}
          /\ UNCHANGED <<clean, gaps, incomplete, leftOut>>
       \/ /\ leftOut' = leftOut \cup {active}
          /\ UNCHANGED <<clean, gaps, incomplete, failures>>
    /\ active' = NoMember
    /\ UNCHANGED <<remaining, exit>>

Failed ==
    \/ failures # {}
    \/ leftOut = Members
    \/ LeftOutFails /\ leftOut # {}

Publish ==
    /\ active = NoMember
    /\ remaining = {}
    /\ exit = Running
    /\ exit' = IF Failed THEN 1
               ELSE IF incomplete # {} /\ ~(GapsFirst /\ gaps # {}) THEN 3
               ELSE IF gaps # {} THEN 2 ELSE 0
    /\ UNCHANGED <<remaining, clean, gaps, incomplete, failures, leftOut, active>>

Ended == exit # Running /\ UNCHANGED vars

Next == Start \/ Finish \/ Publish \/ Ended
Spec == Init /\ [][Next]_vars

ExactlyOneState ==
    /\ clean \cap gaps = {}
    /\ incomplete \cap (clean \cup gaps) = {}
    /\ reports \cap failures = {}
    /\ leftOut \cap (reports \cup failures) = {}
    /\ done \cap remaining = {}
    /\ active \notin (done \cup remaining)
    /\ Members = done \cup remaining \cup ({active} \cap Members)

CompleteOutput == exit # Running => done = Members

FailuresDecide == (exit # Running /\ failures # {}) => exit = 1
IncompleteDecides == (exit # Running /\ incomplete # {} /\ failures = {}) => exit = 3
GapsDecide == (exit # Running /\ gaps # {} /\ incomplete = {} /\ failures = {}) => exit = 2

\* A run that analysed nothing is no success.
NothingIsNoSuccess == (exit # Running /\ reports = {}) => exit = 1
=============================================================================
