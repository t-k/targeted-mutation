----------------------------- MODULE SinceDiff -----------------------------
EXTENDS Naturals, FiniteSets

\* What `--since REV` is compared with, and when, over the packages of one process
\* (src/driver/scope_blame.rs `SinceChanges`, src/driver/mod.rs `run_package_inner`).
\*
\* The user goes on working while the run goes on: commits (the name REV may then mean
\* another commit) and edits files, also back to what they were. The run asks git what
\* REV means once and uses that commit for every later question; it takes the changes
\* once for the whole process (`SinceChanges::pinned`), of the files as they are just
\* before the first package copies them. Each package copies the files when it starts,
\* later for each package. After its copy, each package checks every file it analyses
\* or that is in its directory against the text the changes were taken of
\* (`SinceChanges::misfits`); a file that is not that text is named as not evaluated,
\* has no lines in the scope, and has no hunks undone in it. The scope is made after the
\* check.
\*
\* `Fixed = FALSE` is the run as it was before: REV by name in every git call (before
\* 0.26.0); and, in the 0.26.0 candidate, the changes taken again by each package, the
\* scope made from the hunks before the copy, and the copy checked only for files with
\* hunks, by `scope::fits`, which can accept a text the hunks are not of (a line put above
\* a hunk that only removes lines): modelled as a check that may let a different text
\* through. TLC finds each invariant violated then.
\*
\* Abstraction: a file's text is a version number; version 0 is its text at REV, so a
\* file whose diffed version is 0 has no hunks. The check of the implementation is
\* `scope::is_diffed_text(copy, hunks, text at REV)`: the hunks fit the copy and, undone
\* in it, give the text at REV. That holds exactly when the copy is the text the hunks
\* were taken of (the lines between hunks are those of the old text at places the hunks
\* fix, the lines of the hunks are their new lines), which is version equality here.
\* Line ends are compared without a carriage return before a line feed, as git does where
\* it converts them; that difference is not modelled.

CONSTANTS
    Files,      \* the Rust files a package analyses or has in its directory
    Packages,   \* how many packages the process runs, one after another
    MaxVersion, \* the versions a file's text can take (0: as at REV)
    MaxCommit,  \* how often the user may commit (moving REV)
    Fixed       \* BOOLEAN: the run as it is now

VARIABLES
    ref,      \* the commit the name REV means right now
    tree,     \* [Files -> 0..MaxVersion]: the user's files
    phase,    \* "start" | "diff" | "copying" | "checking" | "running" | "done"
    package,  \* the package that runs now, 1..Packages
    pinned,   \* the commit REV meant at the start (0: not asked yet)
    asked,    \* the commits git was asked about as "REV"
    diffs,    \* how many times the changes were taken
    diffed,   \* [Files -> version]: the text the changes in use were taken of
    copyOf,   \* [Files -> version or None]: the text of a file in this package's copy
    fit,      \* [Files -> "unknown" | "fits" | "misfit"]
    scoped,   \* files whose changed lines are in this package's scope
    undone,   \* files whose hunks were undone in this package's copy
    named     \* files this package reports as not evaluated

vars == <<ref, tree, phase, package, pinned, asked, diffs, diffed, copyOf, fit, scoped,
          undone, named>>

None == MaxVersion + 1

Init ==
    /\ ref = 1
    /\ tree \in [Files -> 0..1]   \* some files changed since REV when the run starts
    /\ phase = "start"
    /\ package = 1
    /\ pinned = 0
    /\ asked = {}
    /\ diffs = 0
    /\ diffed = [f \in Files |-> 0]
    /\ copyOf = [f \in Files |-> None]
    /\ fit = [f \in Files |-> "unknown"]
    /\ scoped = {}
    /\ undone = {}
    /\ named = {}

\* The user, at any time: any text, the one at REV included.
UserEdit(f) ==
    /\ \E v \in (0..MaxVersion) \ {tree[f]} : tree' = [tree EXCEPT ![f] = v]
    /\ UNCHANGED <<ref, phase, package, pinned, asked, diffs, diffed, copyOf, fit, scoped,
                   undone, named>>

UserCommit ==
    /\ ref < MaxCommit
    /\ ref' = ref + 1
    /\ UNCHANGED <<tree, phase, package, pinned, asked, diffs, diffed, copyOf, fit, scoped,
                   undone, named>>

\* The commit a git call of the run is about.
Base == IF Fixed THEN pinned ELSE ref

\* `pinned_since`: REV is resolved once.
Pin ==
    /\ phase = "start"
    /\ pinned' = ref
    /\ phase' = "diff"
    /\ UNCHANGED <<ref, tree, package, asked, diffs, diffed, copyOf, fit, scoped, undone,
                   named>>

\* `SinceChanges::pinned`: the changes, taken by the first package of the process and
\* reused by the others. The run before took them again for each package, and made the
\* scope of the hunks then, before its copy.
TakeDiff ==
    /\ phase = "diff"
    /\ IF Fixed /\ diffs > 0
       THEN UNCHANGED <<asked, diffs, diffed>>
       ELSE /\ asked' = asked \cup {Base}
            /\ diffs' = diffs + 1
            /\ diffed' = tree
    /\ scoped' = IF Fixed THEN {} ELSE {f \in Files : tree[f] # 0}
    /\ phase' = "copying"
    /\ UNCHANGED <<ref, tree, package, pinned, copyOf, fit, undone, named>>

\* The copy is made file by file, a moment later.
Copy(f) ==
    /\ phase = "copying"
    /\ copyOf[f] = None
    /\ copyOf' = [copyOf EXCEPT ![f] = tree[f]]
    /\ phase' = IF \A g \in Files \ {f} : copyOf[g] # None THEN "checking" ELSE phase
    /\ UNCHANGED <<ref, tree, package, pinned, asked, diffs, diffed, fit, scoped, undone,
                   named>>

\* Is the copy of a file the text the changes were taken of? Now: `misfits`, for every
\* file, exactly; the scope gets the lines of a file that is. Before: only files with
\* hunks, and `fits` could say yes to another text.
Check(f) ==
    /\ phase = "checking"
    /\ fit[f] = "unknown"
    /\ \E verdict \in {"fits", "misfit"} :
        /\ IF Fixed
           THEN verdict = IF copyOf[f] = diffed[f] THEN "fits" ELSE "misfit"
           ELSE IF diffed[f] = 0 \/ copyOf[f] = diffed[f]
                THEN verdict = "fits"
                ELSE TRUE
        /\ fit' = [fit EXCEPT ![f] = verdict]
        /\ named' = IF verdict = "misfit" THEN named \cup {f} ELSE named
        /\ scoped' = IF Fixed /\ verdict = "fits" /\ diffed[f] # 0
                     THEN scoped \cup {f}
                     ELSE scoped
    /\ phase' = IF \A g \in Files \ {f} : fit[g] # "unknown" THEN "running" ELSE phase
    /\ UNCHANGED <<ref, tree, package, pinned, asked, diffs, diffed, copyOf, undone>>

\* `SinceChanges::text_at_revision`: a file as it was at REV, asked much later.
ShowAtRevision ==
    /\ phase = "running"
    /\ asked' = asked \cup {Base}
    /\ UNCHANGED <<ref, tree, phase, package, pinned, diffs, diffed, copyOf, fit, scoped,
                   undone, named>>

\* The revert phase, after the mutants: the hunks of a file undone in its copy.
Undo(f) ==
    /\ phase = "running"
    /\ fit[f] = "fits"
    /\ diffed[f] # 0
    /\ f \notin undone
    /\ undone' = undone \cup {f}
    /\ UNCHANGED <<ref, tree, phase, package, pinned, asked, diffs, diffed, copyOf, fit,
                   scoped, named>>

\* The package is done; the next one takes its turn with a copy of its own.
Finish ==
    /\ phase = "running"
    /\ \A f \in Files : f \in undone \/ fit[f] = "misfit" \/ diffed[f] = 0
    /\ IF package < Packages
       THEN /\ package' = package + 1
            /\ phase' = "diff"
            /\ copyOf' = [f \in Files |-> None]
            /\ fit' = [f \in Files |-> "unknown"]
            /\ scoped' = {}
            /\ undone' = {}
            /\ named' = {}
       ELSE /\ phase' = "done"
            /\ UNCHANGED <<package, copyOf, fit, scoped, undone, named>>
    /\ UNCHANGED <<ref, tree, pinned, asked, diffs, diffed>>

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
    /\ package \in 1..Packages
    /\ pinned \in 0..MaxCommit
    /\ asked \subseteq 1..MaxCommit
    /\ diffed \in [Files -> 0..MaxVersion]
    /\ copyOf \in [Files -> 0..None]
    /\ scoped \subseteq Files
    /\ undone \subseteq Files
    /\ named \subseteq Files

\* Every git call of the run is about the same commit.
OneCommit == Cardinality(asked) <= 1

\* The changes are taken once, for every package.
OneDiff == diffs <= 1

Checked == phase \in {"running", "done"}

\* Hunks are undone only in the text they were taken from.
HunksMatchSnapshot == \A f \in undone : copyOf[f] = diffed[f]

\* The changed lines in the scope are lines of the text the changes were taken of.
ScopeOfDiffedText == Checked => \A f \in scoped : copyOf[f] = diffed[f]

\* A file of the copy that differs from REV is analysed as a change of the text it is,
\* or named; a named one is never also tried undone.
NothingSilent ==
    /\ undone \cap named = {}
    /\ Checked => \A f \in Files :
                    copyOf[f] # 0 => (f \in scoped /\ copyOf[f] = diffed[f]) \/ f \in named
=============================================================================
