----------------------------- MODULE SinceDiff -----------------------------
EXTENDS Naturals, FiniteSets

\* What `--since REV` is compared with, and when, over one run of one package
\* (src/driver/scope_blame.rs `SinceChanges`, src/driver/mod.rs).
\*
\* The user goes on working while the run goes on: commits (the name REV may then mean
\* another commit) and edits files. The run asks git what REV means once and uses that
\* commit for every later question; it takes the diff once, of the files as they are
\* just before they are copied; and it undoes the hunks of a file only in a copy that
\* is the text those hunks were taken from, naming the file as not evaluated otherwise.
\*
\* `Fixed = FALSE` is the run as it was before: REV by name in every git call, and a
\* second diff taken late, whose hunks were undone in the copy made at the start. TLC
\* finds each invariant violated then.
\*
\* Abstraction: a file's text is a version number, and "the copy is the text the hunks
\* were taken from" is equality of versions. The implementation checks that each hunk's
\* new lines are where the hunk says (`scope::fits`): an edit that leaves those lines in
\* place is not seen, and changes no hunk either.

CONSTANTS
    Files,      \* the changed files of the package
    MaxVersion, \* how often the user may edit one file
    MaxCommit,  \* how often the user may commit (moving REV)
    Fixed       \* BOOLEAN: the run as it is now

VARIABLES
    ref,      \* the commit the name REV means right now
    tree,     \* [Files -> 0..MaxVersion]: the user's files
    phase,    \* "start" | "pinned" | "copying" | "checking" | "running" | "done"
    pinned,   \* the commit REV meant at the start (0: not asked yet)
    asked,    \* the commits git was asked about as "REV"
    diffs,    \* how many times the diff was taken
    hunksOf,  \* [Files -> version or -1]: the text the hunks of a file were taken from
    copyOf,   \* [Files -> version or -1]: the text of a file in the copy
    fit,      \* [Files -> "unknown" | "fits" | "misfit"]
    undone,   \* files whose hunks were undone in the copy
    named     \* files reported as not evaluated

vars == <<ref, tree, phase, pinned, asked, diffs, hunksOf, copyOf, fit, undone, named>>

None == MaxVersion + 1

Init ==
    /\ ref = 1
    /\ tree = [f \in Files |-> 0]
    /\ phase = "start"
    /\ pinned = 0
    /\ asked = {}
    /\ diffs = 0
    /\ hunksOf = [f \in Files |-> None]
    /\ copyOf = [f \in Files |-> None]
    /\ fit = [f \in Files |-> "unknown"]
    /\ undone = {}
    /\ named = {}

\* The user, at any time.
UserEdit(f) ==
    /\ tree[f] < MaxVersion
    /\ tree' = [tree EXCEPT ![f] = @ + 1]
    /\ UNCHANGED <<ref, phase, pinned, asked, diffs, hunksOf, copyOf, fit, undone, named>>

UserCommit ==
    /\ ref < MaxCommit
    /\ ref' = ref + 1
    /\ UNCHANGED <<tree, phase, pinned, asked, diffs, hunksOf, copyOf, fit, undone, named>>

\* The commit a git call of the run is about.
Base == IF Fixed THEN pinned ELSE ref

\* `pinned_since`: REV is resolved once.
Pin ==
    /\ phase = "start"
    /\ pinned' = ref
    /\ phase' = "pinned"
    /\ UNCHANGED <<ref, tree, asked, diffs, hunksOf, copyOf, fit, undone, named>>

\* `SinceChanges::take`: the one diff, of the files as they are now.
TakeDiff ==
    /\ phase = "pinned"
    /\ asked' = asked \cup {Base}
    /\ diffs' = diffs + 1
    /\ hunksOf' = tree
    /\ phase' = "copying"
    /\ UNCHANGED <<ref, tree, pinned, copyOf, fit, undone, named>>

\* The copy is made file by file, a moment later.
Copy(f) ==
    /\ phase = "copying"
    /\ copyOf[f] = None
    /\ copyOf' = [copyOf EXCEPT ![f] = tree[f]]
    /\ phase' = IF \A g \in Files \ {f} : copyOf[g] # None THEN "checking" ELSE phase
    /\ UNCHANGED <<ref, tree, pinned, asked, diffs, hunksOf, fit, undone, named>>

\* `scope::fits`: is the copy the text the hunks are of? The run before did not ask.
Check(f) ==
    /\ phase = "checking"
    /\ fit[f] = "unknown"
    /\ fit' = [fit EXCEPT ![f] =
                IF Fixed /\ copyOf[f] # hunksOf[f] THEN "misfit" ELSE "fits"]
    /\ named' = IF Fixed /\ copyOf[f] # hunksOf[f] THEN named \cup {f} ELSE named
    /\ phase' = IF \A g \in Files \ {f} : fit[g] # "unknown" THEN "running" ELSE phase
    /\ UNCHANGED <<ref, tree, pinned, asked, diffs, hunksOf, copyOf, undone>>

\* `SinceChanges::text_at_revision`: a file as it was at REV, asked much later.
ShowAtRevision ==
    /\ phase = "running"
    /\ asked' = asked \cup {Base}
    /\ UNCHANGED <<ref, tree, phase, pinned, diffs, hunksOf, copyOf, fit, undone, named>>

\* The revert phase, after the mutants: the hunks of a file undone in its copy. The run
\* before took the diff again here, of the files as they were by then.
Undo(f) ==
    /\ phase = "running"
    /\ fit[f] = "fits"
    /\ f \notin undone
    /\ undone' = undone \cup {f}
    /\ IF Fixed
       THEN UNCHANGED <<asked, diffs, hunksOf>>
       ELSE /\ asked' = asked \cup {Base}
            /\ diffs' = diffs + 1
            /\ hunksOf' = [hunksOf EXCEPT ![f] = tree[f]]
    /\ UNCHANGED <<ref, tree, phase, pinned, copyOf, fit, named>>

Finish ==
    /\ phase = "running"
    /\ \A f \in Files : f \in undone \/ fit[f] = "misfit"
    /\ phase' = "done"
    /\ UNCHANGED <<ref, tree, pinned, asked, diffs, hunksOf, copyOf, fit, undone, named>>

Next ==
    \/ \E f \in Files : UserEdit(f) \/ Copy(f) \/ Check(f) \/ Undo(f)
    \/ UserCommit
    \/ Pin
    \/ TakeDiff
    \/ ShowAtRevision
    \/ Finish
    \/ (phase = "done" /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ ref \in 1..MaxCommit
    /\ tree \in [Files -> 0..MaxVersion]
    /\ pinned \in 0..MaxCommit
    /\ asked \subseteq 1..MaxCommit
    /\ hunksOf \in [Files -> 0..None]
    /\ copyOf \in [Files -> 0..None]
    /\ undone \subseteq Files
    /\ named \subseteq Files

\* Every git call of the run is about the same commit.
OneCommit == Cardinality(asked) <= 1

\* The diff is taken once.
OneDiff == diffs <= 1

\* Hunks are undone only in the text they were taken from.
HunksMatchSnapshot == \A f \in undone : copyOf[f] = hunksOf[f]

\* A changed file is tried undone or named, never both and never neither.
NothingSilent ==
    /\ undone \cap named = {}
    /\ phase = "done" => undone \cup named = Files
=============================================================================
