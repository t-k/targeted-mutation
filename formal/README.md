# Formal Verification Artifacts

Core invariants of `targeted-mutation` — survivor interval arithmetic, combinatorial edge cases, crash recovery, concurrency protocols, and process cleanup — are machine-checked alongside the Rust test suite.

## Lean 4 proofs (`formal/lean/`)

| Model | What it verifies |
|---|---|
| `Planner.lean` | Over mathematical integers and complete observations, the survivor interval is sound and exact, the 3-value trace summary is sufficient, 4-bit comparison truth-table masks and `BitVec` disjoint-bit identities hold, reachability filtering (power-of-two products, masks, remainders) is sound under wrapping, zero-allocation `replace` vs `replacen(..., 1)` equivalence holds, and sequence-end (`first`/`last`) separation holds |

```sh
lean formal/lean/Planner.lean
```

## PICT combinatorial tables (`formal/pict/`)

Combinatorial covering arrays generated from PICT models (with mandatory seed rows verified by `pict-check`) and replayed in Rust tests (`tests/data/*.pict.tsv`):

| Model | Order | Scope |
|---|---|---|
| `planner.pict` | 3-way | Comparison operator, observation shape, literal position, and type range (`plan::tests::pict_table`) |
| `workcopy.pict` | 3-way | Previous file state, user edits, and instrumentation decisions (`driver::tests::work_copy_table`) |
| `reverts.pict` | 3-way | Diff hunks, test-only edits, and `cfg`-disabled code (`scope::tests`) |
| `output-fixture.pict` | 3-way | Staged output fixture ownership and crash recovery (`output_fixture::tests`) |
| `proptest_persistence.pict` | 3-way | Proptest persistence suppression policy (`driver::tests::proptest_persistence_policy_matches_pict_table`) |
| `slice_ends.pict` | 2-way | Sequence receiver shapes and observed lengths (`tests/e2e.rs::slice_end_table`) |
| `unpinned_calls.pict` | 2-way | Test call contexts, argument shapes, and function kinds (`witness::assertions::tests::pict_table`) |
| `output-destinations.pict` | 2-way | Staged output fixture destination conflicts (`output_fixture::tests`) |
| `dogfooding.pict` | 2-way | Suppression and exclusion matrix (`tests/dogfooding_improvements.rs`) |
| `report_evaluation.pict` | 2-way | Report evaluation and CLI exit codes across 15 factors, including mutants of code the build leaves out, weakened-test scope (`none`, `narrowed_out`, `capped`, `baseline_failed`) and zero-mutant runs (`report::tests::evaluation_pict_table`, `tests::report_exit_pict_table`) |
| `weakened_audit.pict` | 2-way | `--since` weakened-test precheck, production-diff boundary, interruption, and summary formatting (`tests/weakened_audit.rs`) |
| `weakened_scope_cap.pict` | 2-way | Mode, scale (including `large_within_cap`), changed-test matches (including `available_zero`), and explicit limits. Only `changed-fns` narrows. Capped `auto` runs prioritize changed tests when identifiable (`weakened_scope::tests::pict_weakened_scope_cap_decision_matrix`). |
| `return-probe.pict` | 3-way | Return-value probes by result type, callable kind, and return path (`tests/return_probe.rs`) |
| `campaign-phases.pict` | 3-way | Baseline and mutant worker counts, recheck mode, and what a mutant that times out does (computes, waits, is slow) beside another: which are confirmed two at a time and which alone (`driver::tests`) |
| `timeout-recheck-entry.pict` | 3-way | Whether a mutant that timed out is run again beside another, and whether its timeout counts there: cores for its test threads, time computed, time that a processor was wanted, memory, and whose limit it is (`driver::tests::timeout_recheck_entry_matches_the_coverage_table`) |
| `test_harness.pict` | 3-way | How a test target is started, by what the manifest says of its harness, what it makes of `--list` and of names of tests, and the selection of tests (`driver::harness::tests`) |
| `cfg_left_out.pict` | 3-way | Code no test reaches, by the `cfg` it is under (known to be off, unknown, on), where it is written, whether it is probed or built, and the mode: unreached, waiting for a rebuild, or not part of the build (`tests/dogfooding_batch_d.rs`) |
| `no_test_binaries.pict` | 2-way | Whether anything is built for a package, by its targets, the other tests asked for and `--lib`; cargo itself is the oracle (`tests/dogfooding_batch_d.rs`) |
| `associated_types.pict` | 2-way | Body replacements for return types that name an associated type, by how it is defined, where it is used and what encloses the `impl` (`instrument::tests`) |
| `workspace_members.pict` | 2-way | Members there is nothing to run for beside tested, failing and gap-ridden ones, by output format and by `--workspace` or `-p` (`tests/dogfooding_batch_b.rs`) |
| `timeout-baseline.pict` | 3-way | Timeout diagnostics by explicit limit, baseline state, and test selection (`driver::tests`) |
| `thread-budget.pict` | 2-way | Available cores and concurrent baseline and mutant jobs (`concurrent_baselines_budget_for_both_phases`) |
| `skip-text.pict` | 2-way | Text skip diagnostics, reasons and display limit (`skipped_text_matrix`) |
| `probe-order.pict` | 2-way | Range access, bound expression and return type layout (`review_probe_order`) |
| `grouped-baseline-jobs.pict` | 3-way | Baseline worker counts, runner grouping, and failures during tracing or timing (`tests/interrupt_and_baseline_timeout.rs`) |
| `bit-disjoint.pict` | 2-way | Disjoint-bit operator equivalence by operator, integer type, and operand shapes (`instrument::tests`) |
| `bit-disjoint-cast.pict` | 2-way | Disjoint-bit detection through casts, shifts, and right-hand side kinds (`instrument::tests`) |
| `runtime-cast-disjoint.pict` | 2-way | Runtime-typed cast probes for disjoint-bit operands (`instrument::tests`) |
| `logic-swap.pict` | 2-way | `&&`/`||` swap planning from short-circuit observations (`plan::tests`) |
| `literal-nearest.pict` | 2-way | Nearest-value wording by literal kind, side, operator, and observation (`report::tests`) |
| `config-file.pict` | 2-way | Config source, package override, CLI override, path base, and validity (`config::tests`) |
| `repair-cache.pict` | 2-way | Repair cache by staged externals, error kind, cache state, and source change (`driver::tests`) |
| `repair-reuse.pict` | 2-way | Repair reuse by cache presence, opt-out, and on-disk state (`driver::tests`) |
| `test-selection-filter.pict` | 2-way | Target selectors, name filters, exact includes/excludes, and ignored tests (`driver::tests`) |
| `workcopy-compare.pict` | 2-way | Work copy content comparison by size, relation, and read outcome (`driver::tests`) |
| `scoped-files.pict` | 2-way | File scope, sibling files, and copy mode (`tests/e2e.rs`) |
| `shared-source-modules.pict` | 2-way | Module kinds, visibility, and location for sources shared between targets (`modules::tests`) |
| `source-positions.pict` | 2-way | Line/column lookup over text shapes, line breaks, and endings (`scope::tests`) |
| `dogfooding_v020.pict` | 2-way | Interruption by stage, format, signal, baseline writing, and workspace mode (`tests/dogfooding_v020.rs`) |
| `dogfooding_v020_1.pict` | 2-way | Interruption by phase, format, checkpoint, and signal (`tests/dogfooding_v020_1.rs`) |
| `survivor_count_formats.pict` | 2-way | Survivor counts from 1 to `u128::MAX` through every output format, single-package and workspace (`tests::survivor_count_pict_table` in `main.rs`) |
| `report_destinations.pict` | 2-way | `--emit-todos` and `--json-out` destination states checked before the run (`tests::report_destinations_pict_table` in `main.rs`) |
| `markdown_escaping.pict` | 2-way | Markup payloads from analysed source in each Markdown report field and mode (`report::tests::markdown_escaping_pict_table`) |
| `config_package_sections.pict` | 2-way | `[package.<name>]` sections against workspace members by config location (`config::tests::package_sections_pict_table`) |
| `config_sections.pict` | 2-way | The `tmt.toml` that several tools share: `[rust]`, its package tables, tables of other languages, what is outside of every section, and broken TOML (`config::tests::config_sections_pict_table`) |
| `exit_gates.pict` | 3-way | The exit code by signal, error, executed and unfinished mutants, gaps and the options for the gap gate, and that of a workspace with a second member, from the specification of the TMT tools; the model has the expected code in it (`tests::exit_gates_pict_table`) |
| `since_changes.pict` | 2-way | Where a change lies (plain module, macro-declared module, include, submodule, untracked) × inherited git environment × diff configuration under `--since` (`tests/since_changes.rs`) |
| `abs_overflow.pict` | 3-way | `iN::MIN.abs()` and its mutant by integer width, value class, overflow checks and debug assertions (`tests/runtime_process.rs`) |
| `unequal_guard.pict` | 3-way | Which operand types let a `!=` guard drop the equal case of an inner comparison (`instrument::tests`) |
| `prim_shadowing.pict` | 2-way | Primitive type names that a file gives to its own types, seen by a `!=` guard (`instrument::tests`) |
| `outliving_output.pict` | 2-way | A command whose output a helper in its own group outlives: build or whole-output command, how it ends (exits, build limit), which pipe the helper holds, stderr beyond a pipe's capacity (`driver::tests`) |
| `source_rebuild.pict` | 2-way | Whether a source mutant's build compiled it: timestamp granularity, clock steps, previous file content and cargo's fresh flag (`driver::tests`) |
| `report_consistency.pict` | 2-way | Suppression, weakened findings, variants at one site, audit and unreported survivors in every output format (`tests/report_consistency.rs::report_consistency_pict_table`) |
| `cli-finish.pict` | 3-way | How a run ends on each output path: interrupted, write failure, run/member failure, `--emit-todos`, checkpoint (`tests::cli_finish_pict_table` in `main.rs`) |
| `output-overlap.pict` | 2-way | Pairs of `--json-out`, `--emit-todos`, `--write-baseline` and baselines that name one file (`tests::output_overlap_pict_table` in `main.rs`) |
| `baseline-write.pict` | 3-way | Rewriting a baseline for one package: full or partial scope, whose entry (own, another package's, without a package, with a reason), `-p` or `--workspace`, sole member or not, found again or not (`baseline::tests`) |
| `readonly-source.pict` | 3-way | A read-only source file in the working copy by mode, what an earlier run left, and what the run does to it: instrument, restore, touch (`driver::tests`) |
| `mutated-trace.pict` | 3-way | A surviving mutant's effect trace by how it was read, what it holds and how the run ended: compared only when read whole, and otherwise reported with the reason (`driver::tests`) |
| `refusal_confirm.pict` | 2-way | A refused build whose errors carry no code: where they point, what the unchanged code and a second build of the mutant do, and what is remembered (`driver::tests`) |
| `lint_cap.pict` | 2-way | Where cargo takes a crate's compiler flags from (variables, `build` and `target` tables, included files), and so where `--cap-lints=allow` is added; cargo itself is the oracle (`driver::lint_cap`) |
| `fork-child-probes.pict` | 3-way | A probe in a child made by fork: which table, used before the fork or not, a new site or not (`fixtures/fork-allocator`, `tests/e2e.rs`) |
| `fixed_operands.pict` | 2-way | What stands on both sides of an operator (literals, constants, sizes, variables, names of either that are the other), where, and so whether a surviving mutant is marked as one that no input tells apart (`instrument::tests`) |
| `effect_order.pict` | 3-way | A quick and a slow test of one survivor: what recording each comes to, where they are, how they are selected and whether their times are known; what is recorded, and what is said of the effects (`driver::effects`) |

```sh
pict formal/pict/planner.pict /o:3 /e:formal/pict/planner.seed.tsv > tests/data/planner.pict.tsv
```

Each table under `tests/data` was generated from its model at the order given above, with the seed rows passed by `/e:`. Which rows PICT picks differs between its builds (macOS and Linux), so `formal/check.sh` does not compare a table with a fresh one: it generates with the table itself as the seed and expects the table's rows back, no more (the table covers the model) and no fewer (no row is one a constraint excludes), and it looks for every seed row in the table. A few later models are kept beside their tables as `tests/data/<name>.pict` with `<name>.seed.tsv` (pairwise). `tests/data/probe-lowering.pict.tsv` and `tests/data/probe-v14.pict.tsv` are maintained by hand: their models were not kept.

## TLA+ models (`formal/tla/`)

| Model | What it verifies |
|---|---|
| `RepairLoop.tla` | Instrument → build → drop-failing-probe loop terminates and ships no uncompilable probe |
| `JobPool.tla` | Parallel runner executes every mutant exactly once and collects all results; a failing or panicking job stops the pool, and no more than workers-1 jobs begin after it |
| `CampaignPhases.tla` | Worker bounds during tracing, baseline timing and mutation, and provisional parallel timeout resolution order: a timeout beside other mutants, under the short limit of quick tests or not, is final only after another run with the whole limit: on its own, or beside up to three others if one of its threads computed all the time without runnable wait. Only a mutant that does not end is found to time out, whatever the first run is taken as a sign of. One that held much memory in its first run is not run again beside another |
| `CheckpointInputs.tla` | A resumed outcome matches the external manifest even when source files stay unchanged |
| `CampaignCheckpoint.tla` | Safe outcome reuse only on exact context/inventory match, including partial completion on `Unable`; compacting the log on open (staged file, rename, a crash in between) keeps every phase's last record, the last campaign and its completion |
| `CheckpointFile.tla` | A file named with `--checkpoint FILE`, which no lock on a work directory covers: one run at a time writes to it, and nothing recorded is lost when a run replaces it by a compacted one while another has the old one open |
| `TraceBacklog.tla` | Per-thread observation batching never loses nearest distances. The test binary keeps its lines in a buffer that is written when it exits, whatever its threads are doing; a program that a test starts may be killed and writes each line at once |
| `WorkCopy.tla` | Crash-safe working copy synchronization across interrupted runs |
| `TargetCoverage.tla` | Uncompiled source targets remain unevaluated and mutated files are restored before recording verdicts |
| `OutputFixture.tla` | Unowned output preservation and ownership journaling across interruptions |
| `WorkLock.tla` | Exclusive cross-process work-directory locking and legacy sentinel isolation |
| `InterruptReap.tla` | Cooperative stop on SIGINT, SIGTERM, SIGHUP and SIGQUIT (an inherited ignore stays ignored), bounded-grace SIGTERM→SIGKILL worker reaping, and follow-on work-lock reacquisition, a bounded wait for the output of an ended command that a helper keeps open, and a report that survives a signal while the baseline waits for its lock |
| `Leftovers.tla` | Only holders of the run's locked description are stopped, never a process that merely opened the mark file; without the system's report of lock holders nobody is stopped; subreaper/PID-1 orphan sweeping (`is_left_candidate`) and draining of leftovers; only holders that started since the run are stopped (a lock taken after the run released its own, and the macOS FHASLOCK flag) |
| `NextestStop.tla` | Process-group reaping before publishing test verdicts |
| `WorkspaceRun.tla` | Multi-package workspace scheduling and isolated member error handling; a member there is nothing to run for does not decide the exit code unless every member is one |
| `TestPoll.tla` | Incremental test output polling and timeout termination |
| `PositionWitness.tla`, `CompoundWitness.tla`, `SharedWitness.tla` | Witness discovery, verification ordering, and shared-build binary preservation; a compound candidate is dropped only if one of its components survives alone (a timeout counts as found out) |
| `WeakenedPrecheck.tla` | Lazy earlier-test precheck, `SavedExecutable` preservation, build-count bound (`<=` baseline builds), pure-test-failure exit gating, SIGINT survivor accounting, and a partial report (later phases not evaluated) when the build that puts the tests back fails |
| `WeakenedScopeCap.tla` | Scoped mutants run first and survive interruption in the report. `auto` retains candidates that the edited test stopped reaching (while another current test still reaches them) until capping (`AutoKeepsPreOnly`) and schedules all within budget (`AutoWithinCapChecksAll`). Explicit narrowing and capping account for exclusions and keep empty narrowed runs partial (`NoSilentDrop`). A cap alone never forces exit `3`. |
| `SinceDiff.tla` | `--since`: REV resolved to one commit once; the changes, with the text of untracked files, read once for every package; each package's copy (a file an earlier run wrote read once) checked to be the text they were read from before any of its lines are scoped, undone or put back as earlier tests; and no changed or new file left silently unevaluated; a changed file deleted during the run, and the package's tests outside its directory, are checked too |
| `SourceCompletion.tla` | Source workers queue completed verdicts. The consumer drains the queue after interruption, saves final verdicts for resume, and reports later completions past unevaluated gaps in catalogue order. Serial retries start after the queue drains. An interruption preserves completed retries and leaves every pending timeout or external kill unconfirmed. |
| `SourceRebuild.tla` | A verdict is recorded only for a binary built from this mutant's source, under coarse timestamps and clock steps; otherwise the mutant is not evaluated |
| `ProbeReentrancy.tla` | A probe entered while the runtime is already working on the same thread (a global allocator, initialisation, recording) takes the original path, records nothing, and never deadlocks |
| `RefusalConfirm.tla` | A refusal with an error that carries no code counts only once the unchanged code builds and the mutant is refused again with the same error; an error the unchanged code gives too is remembered as the environment's, one confirmed as the change's is not; at most two extra builds per confirmation |
| `ForkedProbe.tla` | A child made by fork of a process that has started its runtime records nothing and neither allocates nor waits for the parent's initialisation (a child forked before the parent reached any probe starts a runtime of its own): the process that reads the settings claims them with its id first |
| `BoundedWait.tla` | The test harness's bounded wait: a process past its limit is stopped (SIGTERM, then SIGKILL) with what was seen running under it, reaped, and its output returned whole or shown in the failure |
| `EffectOrder.tla` | The tests of a survivor are recorded in parts, quick ones first, until one shows an effect: an effect that any test shows is found, "no effect" is said only after all tests were recorded whole, and a reason for missing effects only if the run of all selected tests of a binary gave one |

`formal/check.sh` also checks counterexamples in `formal/tla/negative/`. `SourceCompletion_Ordered.cfg` waits for earlier candidates before saving later results. Interrupting that wait must violate `DurableAtStop`. `SourceCompletion_DropQueue.cfg` skips the drain and must violate the same invariant. `SourceCompletion_StopAtGap.cfg` stops reporting at the first missing result and must violate `ReportedPastGaps`. `SourceCompletion_LoseInterrupted.cfg` drops unconfirmed candidates when a later serial retry is interrupted and must violate `RetriesAccounted`. This model assumes successful checkpoint writes, treats worker shutdown as a stop, and abstracts away the distinction between kinds of final verdicts. It models reuse through resume and excludes candidates outside the build. The three of `TraceBacklog` (`NoExitFlush`, `AllKeep`, `LateKept`) leave out the write at the exit, let a program that may be killed keep lines back, and keep back what is added after the exit began; each must violate `EndLosesLittle`. `WeakenedScopeCap_AutoDiscards.cfg` restores the old automatic filtering and must violate `AutoKeepsPreOnly`. `WeakenedScopeCap_IgnoreNarrowedWhenEmpty.cfg` treats an empty narrowed run as complete and must violate `NoSilentDrop`. `CampaignPhases_ShortIsFinal.cfg` takes a timeout under the short limit as the verdict and must violate `TimeoutNeedsTime`. `CampaignPhases_PairIsFinal.cfg` takes every timeout beside one other as the verdict, also of a mutant that waited, and must violate `NoFalseTimeout`. `CampaignPhases_SumsThreads.cfg` goes by the processor time of all threads together, which a mutant that waits can reach too, and must violate `NoFalseTimeout`. `CampaignPhases_FirstRuleInPairs.cfg` asks a run beside one other for no more than the first run, which also counts the wait for a processor, and must violate `NoFalseTimeout`. `CampaignPhases_PairsHungry.cfg` runs mutants that hold much memory beside another and must violate `MemoryForOne`. `CampaignPhases_FiniteCpuFalseTimeout.cfg` lets a finite-CPU mutant that was delayed by runnable wait be confirmed as a timeout beside others and must violate `NoFalseTimeout`. `WorkspaceRun_GapsFirst.cfg` lets a gap override a member that ran no mutants and must violate `IncompleteDecides`. `WorkspaceRun_LeftOutFails.cfg` counts a member there is nothing to run for as a failure and must violate `GapsDecide`. `EffectOrder_QuickDecides.cfg` ends with the first part whatever it shows and must violate `NoEffectLost`. `EffectOrder_PartDecides.cfg` lets a part of the tests say why effects are missing, and `EffectOrder_ForgetsEarlier.cfg` records each part without the ones before it, whose traces may then be empty; both must violate `MissingOnlyIfWhole`. `CheckpointFile_NoRecheck.cfg` uses the file that was locked without looking whether the name still leads there and must violate `NothingRecordedIsLost`. `CheckpointFile_StagedUnlocked.cfg` renames the compacted file before it is locked and must violate `OneRunAtATime`.

```sh
# -metadir keeps TLC's states/ directory out of the repository.
java -cp tla2tools.jar tlc2.TLC -metadir "$(mktemp -d)" -config formal/tla/Leftovers.cfg formal/tla/Leftovers.tla
```

## Property tests (`tests/properties.rs`)

`proptest` checks span validity, line-ending preservation, and valid Rust parsing over generated programs and this repository's own sources:

```sh
cargo test --test properties
PROPTEST_CASES=256 cargo test --test properties
```
