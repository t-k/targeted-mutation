----------------------------- MODULE SinceDiff -----------------------------
EXTENDS Naturals, FiniteSets

\* What `--since REV` is compared with, and when, over the packages of one process
\* (src/driver/scope_blame.rs `SinceChanges`, src/driver/workcopy.rs `WorkCopy`,
\* src/driver/mod.rs `run_package_inner`).
\*
\* The user goes on working while the run goes on: commits (the name REV may then mean
\* another commit) and edits files, also back to what they were, and makes new ones. The
\* run asks git what REV means once and uses that commit for every later question; it
\* takes the changes once for the whole process (`SinceChanges::pinned`), of the files as
\* they are just before the first package copies them, with the text of each file git
\* does not track. Each package copies the files when it starts, later for each package.
\* After its copy, each package checks every file it analyses, that is in its directory, or
\* that its tests lead to (also outside its directory) against the text the changes were
\* taken of (`SinceChanges::misfits`): a file git tracks
\* by its hunks and its text at REV, one it did not track by its text then, and one made
\* since (neither at REV nor among the changes) is not that text. A file that is not the
\* text is named as not evaluated, has no lines in the scope, has no hunks undone in it,
\* and is not put back as one of the earlier tests. A file that had changed and is gone from
\* the copy (deleted since) is named too. The scope is made after the check.
\*
\* A file that an earlier run instrumented is read from the user's tree, not from the
\* copy, every time the run asks for its text (a "warm" file). The run reads it once
\* (`WorkCopy::original` keeps what it read): what is checked is what is analysed, undone
\* and built. The model reads the user's tree for every file at the check and again when
\* the file is analysed, so that a run that read it twice would see an edit between.
\*
\* `Mode` is which run is modelled:
\*   "old": before 0.26.0. REV by name in every git call, the changes taken again for each
\*          package, the scope made from the hunks before the copy, only files with hunks
\*          checked, by `scope::fits`, which can accept a text the hunks are not of.
\*   "r1":  the 0.26.0 candidate after the first review. One commit, one diff, the scope
\*          after an exact check of the files git tracks; but an untracked file was
\*          scoped whole whatever its text, a file made since was skipped, a warm file was
\*          read again for analysis (and only `fits` checked then), and a test module
\*          that failed the check could still be put back as an earlier test.
\*   "r2":  after the second review. As now, but a test the package reaches outside its
\*          directory was not checked (and its later text was taken for the tests), and a
\*          changed file deleted since was passed over.
\*   "now": as above.
\* TLC finds an invariant violated for "old", "r1" and "r2" and none for "now".
\*
\* Abstraction: a file's text is a version number; version 0 is its text at REV, or "no
\* such file" for one that git does not track (`Untracked`) or that is made later
\* (`Created`). The check of a tracked file is `scope::is_diffed_text(copy, hunks, text at
\* REV)`: the hunks fit the copy and, undone in it, give the text at REV. That holds exactly
\* when the copy is the text the hunks were taken of (the lines between hunks are those of
\* the old text at places the hunks fix, the lines of the hunks are their new lines), which
\* is version equality here. An untracked file is compared with the text it had, also
\* version equality. A tracked file can also be deleted (`Gone`). A file the copy does not
\* have and that had not changed is not checked (it is in no build), as an untracked or
\* created file at version 0 is not. Line ends are compared without a
\* carriage return before a line feed, as git does where it converts them; that is not
\* modelled.
\*
\* Not modelled: links (a file reached through a symbolic link is checked where it is, a
\* change to it is named rather than analysed, and a changed link is named: a path, not a
\* text), which files a package reaches (`Files` are those it does; the graphs that tell
\* them, the rule that an include that cannot be followed makes every unanalysed change the
\* package's, and the rule that a deleted change outside every other member's directory
\* is the package's are tested, not modelled), and git's own ignore rules (an ignored file
\* is not one of `Files`).

CONSTANTS
    Files,      \* the Rust files a package analyses or has in its directory
    Untracked,  \* those git does not track when the changes are taken
    Created,    \* those that are not there when the changes are taken
    Outside,    \* tests of the package outside its directory (`#[path]`), tracked
    Packages,   \* how many packages the process runs, one after another
    MaxVersion, \* the versions a file's text can take (0: as at REV)
    MaxCommit,  \* how often the user may commit (moving REV)
    Mode        \* "old" | "r1" | "r2" | "now"

ASSUME Untracked \subseteq Files /\ Created \subseteq Files /\ Untracked \cap Created = {}
ASSUME Outside \subseteq Files \ (Untracked \cup Created)

VARIABLES
    ref,        \* the commit the name REV means right now
    tree,       \* [Files -> 0..MaxVersion]: the user's files
    phase,      \* "start" | "diff" | "copying" | "checking" | "analysing" | "running" | "done"
    package,    \* the package that runs now, 1..Packages
    pinned,     \* the commit REV meant at the start (0: not asked yet)
    asked,      \* the commits git was asked about as "REV"
    diffs,      \* how many times the changes were taken
    diffed,     \* [Files -> version]: the text the changes in use were taken of
    copyOf,     \* [Files -> version or None]: the text of a file the check read
    analysedOf, \* [Files -> version or None]: the text of a file the analysis read
    fit,        \* [Files -> "unknown" | "fits" | "misfit" | "skip"]
    scoped,     \* files whose changed lines are in this package's scope
    undone,     \* files whose hunks were undone in this package's copy
    restored,   \* files put back as they were for the earlier tests
    named       \* files this package reports as not evaluated

vars == <<ref, tree, phase, package, pinned, asked, diffs, diffed, copyOf, analysedOf, fit,
          scoped, undone, restored, named>>

None == MaxVersion + 1
Gone == MaxVersion + 2  \* a tracked file deleted
New == Untracked \cup Created
Texts(f) == IF f \in New THEN 0..MaxVersion ELSE (0..MaxVersion) \cup {Gone}
\* Not there: for a new file version 0, for a tracked one `Gone`.
IsAbsent(f, v) == IF f \in New THEN v = 0 ELSE v = Gone
\* Not in the copy, and not a change when the changes were taken: in no build.
Unused(f) == IsAbsent(f, copyOf[f]) /\ (IsAbsent(f, diffed[f]) \/ diffed[f] = 0)

Init ==
    /\ ref = 1
    /\ tree \in [Files -> {0, 1, Gone}]
    /\ \A f \in Created : tree[f] = 0
    /\ \A f \in Untracked : tree[f] = 1
    /\ phase = "start"
    /\ package = 1
    /\ pinned = 0
    /\ asked = {}
    /\ diffs = 0
    /\ diffed = [f \in Files |-> 0]
    /\ copyOf = [f \in Files |-> None]
    /\ analysedOf = [f \in Files |-> None]
    /\ fit = [f \in Files |-> "unknown"]
    /\ scoped = {}
    /\ undone = {}
    /\ restored = {}
    /\ named = {}

Rest == <<pinned, asked, diffs, diffed, copyOf, analysedOf, fit, scoped, undone, restored,
          named>>

\* The user, at any time: any text, the one at REV included.
UserEdit(f) ==
    /\ \E v \in Texts(f) \ {tree[f]} : tree' = [tree EXCEPT ![f] = v]
    /\ UNCHANGED <<ref, phase, package>>
    /\ UNCHANGED Rest

UserCommit ==
    /\ ref < MaxCommit
    /\ ref' = ref + 1
    /\ UNCHANGED <<tree, phase, package>>
    /\ UNCHANGED Rest

\* The commit a git call of the run is about.
Base == IF Mode = "old" THEN ref ELSE pinned

\* `pinned_since`: REV is resolved once.
Pin ==
    /\ phase = "start"
    /\ pinned' = ref
    /\ phase' = "diff"
    /\ UNCHANGED <<ref, tree, package, asked, diffs, diffed, copyOf, analysedOf, fit, scoped,
                   undone, restored, named>>

\* `SinceChanges::pinned`: the changes, taken by the first package of the process and
\* reused by the others. The run before took them again for each package, and made the
\* scope of the hunks then, before its copy.
TakeDiff ==
    /\ phase = "diff"
    /\ IF Mode # "old" /\ diffs > 0
       THEN UNCHANGED <<asked, diffs, diffed>>
       ELSE /\ asked' = asked \cup {Base}
            /\ diffs' = diffs + 1
            /\ diffed' = tree
    /\ scoped' = IF Mode = "old" THEN {f \in Files : tree[f] # 0} ELSE {}
    /\ phase' = "copying"
    /\ UNCHANGED <<ref, tree, package, pinned, copyOf, analysedOf, fit, undone, restored,
                   named>>

\* The copy is made, and the check reads the user's text, file by file.
Copy(f) ==
    /\ phase = "copying"
    /\ copyOf[f] = None
    /\ copyOf' = [copyOf EXCEPT ![f] = tree[f]]
    /\ phase' = IF \A g \in Files \ {f} : copyOf[g] # None THEN "checking" ELSE phase
    /\ UNCHANGED <<ref, tree, package, pinned, asked, diffs, diffed, analysedOf, fit, scoped,
                   undone, restored, named>>

\* Is the copy of a file the text the changes were taken of?
Verdicts(f) ==
    IF Unused(f) THEN {"skip"}
    ELSE CASE Mode = "now" ->
                {IF copyOf[f] = diffed[f] THEN "fits" ELSE "misfit"}
           [] IsAbsent(f, copyOf[f]) \/ (Mode # "old" /\ f \in Outside) -> {"skip"}
           [] Mode = "r2" ->
                {IF copyOf[f] = diffed[f] THEN "fits" ELSE "misfit"}
           [] Mode = "r1" ->
                IF f \in Untracked THEN {"fits"}
                ELSE IF f \in Created /\ diffed[f] = 0 THEN {"skip"}
                ELSE {IF copyOf[f] = diffed[f] THEN "fits" ELSE "misfit"}
           [] Mode = "old" ->
                IF diffed[f] = 0 \/ copyOf[f] = diffed[f] THEN {"fits"}
                ELSE {"fits", "misfit"}

Check(f) ==
    /\ phase = "checking"
    /\ fit[f] = "unknown"
    /\ \E verdict \in Verdicts(f) :
        /\ fit' = [fit EXCEPT ![f] = verdict]
        /\ named' = IF verdict = "misfit" THEN named \cup {f} ELSE named
        /\ scoped' = IF Mode # "old" /\ verdict = "fits" /\ diffed[f] \notin {0, Gone}
                     THEN scoped \cup {f}
                     ELSE scoped
    /\ phase' = IF \A g \in Files \ {f} : fit[g] # "unknown" THEN "analysing" ELSE phase
    /\ UNCHANGED <<ref, tree, package, pinned, asked, diffs, diffed, copyOf, analysedOf,
                   undone, restored>>

\* Discovery reads the text it analyses (and undoes the hunks in): now the one the check
\* read; before, the user's tree again, with only `fits` asked then (a later misfit drops
\* the file's sites, but may let a different text through).
Analyse(f) ==
    /\ phase = "analysing"
    /\ analysedOf[f] = None
    /\ IF Mode \in {"r2", "now"}
       THEN /\ analysedOf' = [analysedOf EXCEPT ![f] = copyOf[f]]
            /\ UNCHANGED <<fit, scoped, named>>
       ELSE /\ analysedOf' = [analysedOf EXCEPT ![f] = tree[f]]
            /\ \/ UNCHANGED <<fit, scoped, named>>
               \/ /\ tree[f] # copyOf[f]
                  /\ fit[f] = "fits"
                  /\ diffed[f] # 0
                  /\ fit' = [fit EXCEPT ![f] = "misfit"]
                  /\ scoped' = scoped \ {f}
                  /\ named' = named \cup {f}
    /\ phase' = IF \A g \in Files \ {f} : analysedOf[g] # None THEN "running" ELSE phase
    /\ UNCHANGED <<ref, tree, package, pinned, asked, diffs, diffed, copyOf, undone,
                   restored>>

\* `SinceChanges::text_at_revision`: a file as it was at REV, asked much later.
ShowAtRevision ==
    /\ phase = "running"
    /\ asked' = asked \cup {Base}
    /\ UNCHANGED <<ref, tree, phase, package, pinned, diffs, diffed, copyOf, analysedOf, fit,
                   scoped, undone, restored, named>>

\* The revert phase, after the mutants: the hunks of a file undone in the text analysed.
Undo(f) ==
    /\ phase = "running"
    /\ fit[f] = "fits"
    /\ diffed[f] \notin {0, Gone}
    /\ f \notin New
    /\ f \notin undone
    /\ undone' = undone \cup {f}
    /\ UNCHANGED <<ref, tree, phase, package, pinned, asked, diffs, diffed, copyOf,
                   analysedOf, fit, scoped, restored, named>>

\* The earlier tests: a changed test module put back as it was. Now only one that is the
\* text the changes were taken of; before, any changed one, and one outside the package's
\* directory unchecked.
Restore(f) ==
    /\ phase = "running"
    /\ diffed[f] # 0 \/ copyOf[f] # 0
    /\ f \notin New
    /\ ~IsAbsent(f, copyOf[f])
    /\ IF fit[f] = "skip"
       THEN Mode # "now" /\ f \in Outside
       ELSE Mode # "now" \/ fit[f] = "fits"
    /\ f \notin restored
    /\ restored' = restored \cup {f}
    /\ UNCHANGED <<ref, tree, phase, package, pinned, asked, diffs, diffed, copyOf,
                   analysedOf, fit, scoped, undone, named>>

\* The package is done; the next one takes its turn with a copy of its own.
Finish ==
    /\ phase = "running"
    /\ IF package < Packages
       THEN /\ package' = package + 1
            /\ phase' = "diff"
            /\ copyOf' = [f \in Files |-> None]
            /\ analysedOf' = [f \in Files |-> None]
            /\ fit' = [f \in Files |-> "unknown"]
            /\ scoped' = {}
            /\ undone' = {}
            /\ restored' = {}
            /\ named' = {}
       ELSE /\ phase' = "done"
            /\ UNCHANGED <<package, copyOf, analysedOf, fit, scoped, undone, restored, named>>
    /\ UNCHANGED <<ref, tree, pinned, asked, diffs, diffed>>

Next ==
    \/ \E f \in Files :
        UserEdit(f) \/ Copy(f) \/ Check(f) \/ Analyse(f) \/ Undo(f) \/ Restore(f)
    \/ UserCommit
    \/ Pin
    \/ TakeDiff
    \/ ShowAtRevision
    \/ Finish
    \/ (phase = "done" /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ ref \in 1..MaxCommit
    /\ tree \in [Files -> 0..Gone]
    /\ package \in 1..Packages
    /\ pinned \in 0..MaxCommit
    /\ asked \subseteq 1..MaxCommit
    /\ diffed \in [Files -> 0..Gone]
    /\ copyOf \in [Files -> 0..Gone]
    /\ analysedOf \in [Files -> 0..Gone]
    /\ scoped \subseteq Files
    /\ undone \subseteq Files
    /\ restored \subseteq Files
    /\ named \subseteq Files

\* Every git call of the run is about the same commit.
OneCommit == Cardinality(asked) <= 1

\* The changes are taken once, for every package.
OneDiff == diffs <= 1

Checked == phase \in {"analysing", "running", "done"}

\* Hunks are undone only in the text they were taken from.
HunksMatchSnapshot == \A f \in undone : analysedOf[f] = diffed[f]

\* The changed lines in the scope are lines of the text the changes were taken of, in the
\* text the check read and in the one analysed.
ScopeOfDiffedText ==
    Checked => \A f \in scoped :
                  /\ copyOf[f] = diffed[f]
                  /\ analysedOf[f] \in {None, diffed[f]}

\* The earlier tests are put together only of texts the changes were taken of.
EarlierTestsOfDiffedText == \A f \in restored : copyOf[f] = diffed[f]

\* A file of the copy that differs from REV, or that had changed and is gone, is analysed
\* as a change of the text it is, or named; a named one is never also tried undone.
NothingSilent ==
    /\ undone \cap named = {}
    /\ Checked => \A f \in Files :
                    (copyOf[f] # 0 \/ diffed[f] # 0) /\ ~Unused(f) =>
                        (f \in scoped /\ copyOf[f] = diffed[f]) \/ f \in named
=============================================================================
