# Changelog

All notable changes to `targeted-mutation` (`cargo tmt`) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.34.0] - 2026-12-29

### Changed

- An unresolved external SIGKILL now makes the run incomplete (exit code 3), including in serial runs and witness checks. JSON and SARIF report the count in `external_sigkills`. An interrupted check of an existing survivor leaves its mutant totals unchanged.
- Changing `--jobs` starts a new `--source-only` checkpoint campaign.

### Fixed

- nextest crashes and leak failures count as failed tests. Captured test output cannot supply verdicts. Failure logs are read incrementally with a 64 KiB line limit.
- Interrupted serial timeout rechecks now count as unconfirmed in `timeout_rechecks`.

## [0.33.0] - 2026-12-27

### Added

- **`--effects-budget SECONDS` (`effects_budget` in `tmt.toml`).** Caps the wall-clock time spent starting survivor effect traces per package so large survivor sets do not stall the end of a run.
- **Mutant execution breakdown in `timings.mutants_detail`.** JSON and SARIF reports break down mutant evaluation into first pass, paired/parallel rechecks, serial rechecks, and confirmation passes.
- **Additional runtime probes and binary root instrumentation.** Runtime probes now cover more function body replacements (such as `Option`, `Result`, `bool`, and common collection/string return types) and eligible single-consumer binary roots, reducing the number of mutants that require per-mutant recompilation.

### Changed

- **Faster parallel mutant execution and timeout rechecks.**
  - Parallel probes use provisional limits based on baseline test timings instead of a fixed 200ms cliff, and cache unmutated subset runs per thread so repeated failures/timeouts avoid redundant work.
  - CPU-bound timeout rechecks scale up to four concurrent workers on multi-core machines, and require pure CPU time (without runnable wait) to confirm a parallel timeout so CPU-oversubscribed runs do not produce false timeouts.
  - Parallel source-mutant evaluation (`--source-only` / `--rebuild` with `--jobs N`) uses a dynamic work queue across up to four isolated worker copies (activated when at least 16 source mutants are pending), compiles and tests the library target first before building integration tests, and uses `line-tables-only` debug info unless overridden by the manifest or Cargo config.
- **Workspace build cache sharing and batched checkpoints.** `--workspace` runs reuse compiled dependency artifacts across members via a shared target directory, and checkpoint writes are batched across concurrent workers.
- **Reduced memory and tracing overhead.** Test identifiers are interned across trace analysis and propagation, effect tracing avoids quadratic scans over surviving mutants, and static unsigned bounds recognize more equivalent mutants without running them.
- **Single-job speed hint and cleaner progress output.** Single-job text runs suggest raising `--jobs` once when estimated or actual mutant time exceeds 30 seconds or at least two mutants time out. Progress lines separate `unviable` outcomes from `unable` and truncate long waiting-mutant lists after five entries.

### Fixed

- **Parallel source workers isolate compiled `CARGO_BIN_EXE_*` paths and rebuild binary targets.** Each parallel source worker cleans and rebuilds target packages (keeping compiled dependencies) so integration tests invoke the worker's own mutated binary instead of the parent's unmutated binary, and library unit tests that invoke built binaries do not false-kill survivors.
- **Disambiguated Cargo package selection with `path+file://` specs.** Package flags (`-p`) now use full `path+file://` package ID specifications matching Cargo's URL encoding, preventing ambiguity errors when a transitive dev-dependency depends on the same crate name and version as the package under test.
- **Relative Cargo vendor directories in worker copies.** Worker copies rewrite relative `.cargo/config(.toml)` vendor paths to absolute paths so offline and vendored workspaces build cleanly in parallel source workers.
- **External `SIGKILL` recovery in parallel runs.** Parallel Unix probe and source runs terminated by an external `SIGKILL` (such as OOM) are retried serially when timeout rechecks are enabled instead of failing or misclassifying the mutant.
- **Accurate partial-evaluation wording for source-only timeouts.** Text and Markdown reports now accurately state when a run is partial because source-only mutants timed out.

## [0.32.0] - 2026-12-24

This version follows the specification that the TMT tools for all languages share: one configuration file, the same exit codes, rule names and option meanings. The changes under “Changed” can alter what an existing setup does.

### Changed

- **`--since REV` compares with the merge base of `REV` and `HEAD`.** `--since origin/main` took what others had merged into `main` meanwhile for changes of the branch, turned around. Passing `"$(git merge-base origin/main HEAD)"` gives the same result as before. A commit without a merge base, as in a shallow clone, is an error that says how to fetch the history; a tree object is compared as before.
- **Results that contradict each other exit with `3`, not `2`.** An unstable prediction and an `--audit` discrepancy say that the evaluation cannot be relied on, not that a test is missing. `gate.reason` is `unstable_results`, and `evaluation` is `"partial"`. A script that takes `2` for them has to look at `3`.
- **A run in which every gap is accepted exits with `0` also when no mutant was run.** With `--no-verify`, a run whose only gaps were in the baseline or under `tmt:ignore` ended with `3` (`no_mutants_executed`). Code that no test reaches still does that.
- **In a workspace, every `3` counts more than a `2`.** A member in which no mutant was executed was passed over when another member had gaps, and the run ended with `2`. The order is now interrupted > `1` > `3` > `2` > `0`, in every format.
- **Configuration files that are symbolic links are refused**, with `--config` too. A link that led out of the directory was refused before, and a dangling one was passed over as if there were no file. When the file is searched for, a `.config` or `.cargo` directory that is a link is not followed either.
- **The search for `tmt.toml` goes up to the directory that holds `.git`.** It ended at the Cargo workspace root, so the file at the top of a repository with several languages was not found from a workspace below it. Outside a repository it still ends at the workspace root. On Unix, a file above the workspace root is refused if another user owns it (other than root), or if group or others can write it. Without `--quiet`, the file that is used is named on stderr.

### Added

- **A `tmt.toml` for all TMT tools.** `cargo tmt` reads `[rust]` and `[rust.package.<name>]` and leaves `[c]`, `[go]`, `[kotlin]`, `[swift]`, `[python]`, `[ts]` and `[fstar]` to their tools. Any other table is an error, and so is a setting outside of `[rust]` in such a file. A file with the settings at its top level still works.
- **`--rule NAME`, `--exclude-rule NAME` and `--list-rules`.** They choose mutants by the names that the TMT tools share, such as `integer-threshold` (also `rule` and `exclude_rule` in `tmt.toml`). `--list --json` gives the rule of each candidate, and `analysis.rules` and `analysis.exclude_rules` say what was chosen.
- **`--no-fail-on-gaps` and `--fail-on-gaps`** (`fail_on_gaps` in `tmt.toml`). Gaps are reported and the run ends with `0` in place of `2`. Errors and incomplete runs keep their codes. JSON has `gate.fail_on_gaps`, and the reason `gaps_not_gated`.
- **`--checkpoint FILE`.** The results are kept in a file of your choice, for example one that CI restores. Without a value it is the file in the work directory, as before. A directory, FIFO, symbolic link or (on Unix) hard link is refused before anything is built, and so is a file of the tool inside the work directory. Two runs cannot use one file at the same time (not enforced on Windows). An argument that follows `--checkpoint` is now taken for the file: `cargo tmt --checkpoint DIR` has to be `cargo tmt DIR --checkpoint`, which the error says.

### Fixed

- **A float literal is moved within the type it is inferred to have.** For `x < 1e8` with an `f32` as `x`, the report could name `x < 99999999.0`, which is the same comparison: the two literals are one `f32`. Only a literal with the suffix `_f32` was looked at as one. The tests' run now says what type the operands have. Literals in parentheses (`x < (0.5)`) are taken for literals too.

## [0.31.0] - 2026-12-24

### Changed

- **Code that a `cfg` leaves out is no longer called unreached.** Without `--rebuild`, a module under `#[cfg(feature = "serde")]` or `#[cfg(windows)]` that the build does not compile was listed as an unreached file with the advice to use `--exclude-file`, and its `const fn` counted among the mutants that `--rebuild` runs, which then ran none of them. Such code is now reported as in `--rebuild` and `--source-only`: in `skipped` with the reason `source_not_built`, and in one line of the text and Markdown reports that names the files. It is not in `unreached`, `unreached_files` or `mutants_not_built`; mutants that would need a build of their own are in `mutants_not_evaluated` and `mutants_not_compiled`. This holds only where it is certain: code of a target that was not built, or under a `--cfg` of your own within a file that is compiled, is reported as before. Exit codes and `evaluation` do not change. `--list` builds nothing and still lists such code.
- **Input gaps name the test program where no test is known.** Code reached only by a test program with a harness of its own, or by threads that belong to no test, was `reached by: ?`. It is now ``all tests of `url_wpt` ``, as in assertion gaps. Where some tests are known, only those are named. The same goes for `tests` in JSON and SARIF.
- **A package without tests is told so before anything is built.** For a package with `[lib] test = false` and no other tests, the instrumented crate was built first, sometimes twice, only to end with `has no test binaries`.
- **Endless loops are confirmed two at a time also with as many jobs as cores.** `--jobs 4` on four cores runs eight test threads or more, so that an endless loop computes for half of its first limit. It was asked for nine tenths, and all such mutants were run again one by one. The time that a thread waited for a processor now counts too (Linux). Where that is not known (macOS, or a kernel that does not count it), the part asked for goes by the cores there are for each test thread, but is never less than a quarter of the limit. This only chooses what is run beside another: a timeout there still counts only if one thread computed for nine tenths of the whole limit, and any other is settled by a run alone. Where two mutants have more test threads than there are cores (two or three cores), the choice is as before.
- **Effects are traced with the quick tests first.** Every survivor was replayed with all tests that reach it, so that one test that takes a minute while it is traced (`http`) was run for each of them, and effect tracing took up to 40% of a run. Now the quickest test programs go first, and within one the quick tests before those that take four times as long or more (and at least half a second). The first replay that shows an effect ends it. The slower tests are still run where the quick ones show nothing, so a finding loses its effects only if no test shows one, and `effects_missing` is given only after all of them. `effects` may therefore name fewer tests than before; `tests` does not change. Test times are taken from the baseline run (libtest). Where they are not known (nextest, doctests, a harness of its own), only the order of the test programs changes.
- **Function bodies that only call `default()` are not replaced by `Default::default()`.** `fn new() -> Self { Self::default() }`, or `Builder::default()` where the function returns `Builder`, got a mutant that is the same code. Other values for the body are still tried. A type with a `default` of its own beside the trait's in the same file keeps the mutant, and so does one named by an alias of that file.

### Fixed

- **Mutants that no input can tell apart in this build are marked `likely_equivalent`.** `|` and `^` between two constants without a common bit (`libc::O_CREAT | libc::O_TRUNC`), comparisons of constants with `size_of`, `size_of_val`, `align_of` or `usize::BITS` in them (`size_of::<usize>() < 8`), and comparisons of arrays without elements (`[u8; 0]`) were reported as input gaps that ask for an input there is none of. They are still reported, with the reason and a `// tmt:ignore[...]` comment to copy, but `add_tests` is empty and `--ignore-likely-equivalent` leaves them out of the exit code. Variables, constants with a common bit, `static mut`, constants imported under another name, and sizes that go by a type parameter are reported as before.
- **Functions that return an associated type are replaced by values of that type.** `fn deref(&self) -> &Self::Target` with `type Target = str` got `Default::default()` alone, which does not compile. It now gets `""` and `"xyzzy"`, and `Option<Self::Item>` with `type Item = u32` gets `None`, `Some(0)` and `Some(1)`. The type is looked up in the same `impl` block; one defined twice under different `cfg`s, or with type parameters, is left as it was, and so is a return type that would then be made of more than six types. Baseline entries for `Default::default()` in such a function may no longer match.
- **A file that only a test compiles is part of the build.** Where the library leaves a file out (`#[cfg(feature = "extra")] mod shared;`) and a test takes it in by its path (`#[path = "../src/shared.rs"] mod shared;`), `--rebuild` and `--source-only` did not build its mutants and called them `source_not_built`.
- **Mutants that fill the memory are not run again beside another (Linux and macOS).** An endless loop that also collects something can take gigabytes until its limit, and two at a time could use up the memory of the machine. A mutant whose test program held 256 MiB or more when its first run was stopped is now confirmed alone. The memory of programs that the tests start is not counted.

## [0.30.0] - 2026-12-23

### Added

- **Phase timings in JSON.** `timings` has the seconds that setup, build, baseline, mutants, audit, effect tracing, source mutants, undone changes, witnesses and the report took, and their total. SARIF has it under `properties.timings`. These numbers differ from run to run: leave `timings` out where two reports are compared as a whole.
- **Progress of effect tracing.** `tracing survivors: 7/87 completed` is printed every five seconds and at the end, with an estimate of the time that is left. Nothing was said for minutes before.
- **Why a survivor has no traced effects.** When the traced run of a mutant timed out, failed or left an incomplete trace, the finding had no `with the mutant, ...` line and no reason. The text now says why, and JSON has `effects_missing` (`timeout`, `test_failed`, `unable`, `incomplete_trace`).
- **SARIF has the tool version and where code ends.** `tool.driver.version`, and `endLine` and `endColumn` in regions.

### Changed

- **Every finding of a package has an `id` of its own.** The values a function body is replaced by, the result and the body of a function, the bounds of a `clamp`, and expressions that differ only after the hundredth character shared one. The first keeps it, and the others end in `~` and eight hexadecimal digits, also where they are the only one reported. Baselines of earlier versions still accept what they list, and rewriting one keeps the reasons. Baseline files have a new optional field, `finding_variants`, for entries of code that is cut; earlier versions ignore it. `tmtFindingId/v2` and `v3` in SARIF are unchanged, so code scanning alerts stay the same, but for one case: mutants built from source in two long expressions that are cut alike were one finding, and are two now. `cargo tmt explain` with a full `id` shows that finding alone; with a place it still shows all findings there.
- **The estimate before a run is a range,** `est. ~40s to 8m0s`: from every mutant being found out by the quickest test program to every mutant surviving all its tests. The same goes for mutants that are built one by one. It was the second number only, 10 to 38 times what runs took. Time limits that mutants run into are in neither, and the line says so (`excluding timeouts`).
- **The trace of a test binary is written in blocks.** The runtime wrote every line of the trace by itself, which made tracing about a hundred times slower on a shared directory (a bind mount, a virtual machine). The test binary now writes a full buffer, every 20 ms, and when it exits. Programs that tests start still write each line at once, because they may be killed.
- **With `--jobs N`, endless loops under quick tests hold a worker for a shorter time.** Where the tests take less than 0.2 s, a mutant first gets `1s + 5x` the baseline instead of `5s + 5x`. One that runs out of it is run again with the whole limit, and that run decides. Runs with one worker, an explicit `--timeout` or `--timeout-recheck none` keep the limits as they were.
- **With `--jobs 4` or more, endless loops are confirmed two at a time (Linux and macOS).** Every mutant that timed out beside others was run again by itself, which was half or more of the time where there were many. Two that used the processor for their whole limit now run together, each with the whole limit. A timeout there counts only if one thread of the test program used the processor all the time once more; any other is settled by a run alone, as before. Runs with `--timeout`, `--test-wrapper`, nextest or doctests, and all runs on other systems (Windows), where that time is not known, are confirmed one by one.
- **The estimate for mutants built one by one leaves out what is compiled once.** `--rebuild` and `--source-only` took the whole first build, dependencies included, for each mutant, and said 3 to 6 times what runs took. The estimate now takes the part of that build after the last dependency (packages that use the mutated one, and those of `--also-test` and `--dependents`, are not among these), and for later phases the measured time of the builds so far.
- **Functions that return `Ordering` are replaced by `Less`, `Equal` and `Greater`** instead of `Default::default()`, which never compiled.

### Fixed

- **No thresholds that a type does not have.** `minor > 0` on a `u64` was reported to pass every test as `minor > -1`, which does not compile, and `bound < 1` as `bound < 0`, which is never true. Such mutants, where they are switched on in the built tests, are now shown as `true` and `false`; mutants built from source are shown as the source that was built. Baseline entries and `// tmt:ignore[...]` comments with the earlier wording still accept them.
- **Lints of the crate no longer refuse probes, the runtime or mutants.** `[lints.rust]`, `#![deny(warnings)]`, `#![forbid(..)]` and `RUSTFLAGS=-Dwarnings` could stop the run with a build error in `src/__tmt_rt.rs`, or silently drop sites whose probe had extra parentheses and count source mutants as not compiling. Builds in the working copy now run with `--cap-lints=allow`, added to the compiler flags that cargo already uses, including those of `.cargo/config.toml`. A cached list of sites that failed to compile is made anew.
- **Probes keep `errno` (Unix).** A probe between a failed system call and `io::Error::last_os_error()` could change the error the code saw, so that tests failed now and then while being traced.
- **Tests that limit their open files pass while being traced (Unix).** The trace file is opened before `main` instead of at the first probe, by when a test may have lowered `RLIMIT_NOFILE` to exactly what it needs.
- **Test targets with `harness = false` find mutants.** They were given `--test-threads` and `--exact`; a program that takes its arguments for names of cases then ran nothing, succeeded, and its mutants were reported as survivors. They now run whole and without arguments, as by `cargo test`. A note says so, and `analysis.custom_harnesses` names them. A harness that takes the arguments of libtest (`tester::test_main`) is still run with them, so that a mutant meets only the tests that reach it: it is asked once for its list of tests, and whether it goes by several names, or by one where tests are selected (`--isolate-tests`, `--include-test`, `--exclude-test`, ...). A list alone is not enough. Listing tests now has the limit of `--baseline-timeout`.
- **`--workspace` skips members there is nothing to run for.** A member without a lib or bin target or without a test binary made the whole run exit `1` and hid the gaps of the others. It is now reported as skipped (`skipped_members` in JSON, `skipped_member` in JSONL, a note in SARIF and Markdown). If every member is skipped, or the package was named with `-p`, it is still an error.
- **Errors about packages say what to do.** A package without test binaries is told of `--doc` and `--dependents`, the root of a workspace of its members and `--workspace`, and an unknown `-p` of the nearest names.
- **Replaced function bodies compile in `no_std` crates that use `alloc`.** `Vec`, `Box`, `String` and `vec!` were not in scope there.
- **Equal operands that a `!=` guard rules out are no longer reported for fields and variables bound by a pattern,** where the trace shows that both are numbers. Types with a `PartialOrd` of their own are reported as before.
- **`--source-only` does not report code that a `cfg` leaves out as survivors.** Only features were looked at; `debug_assertions` and the settings of the target now count too. Where compiler flags may set them, also in a file that `.cargo/config.toml` includes, such code is built and run. Such mutants are not evaluated (`source_not_built`). They do not make the run exit `3` while other mutants ran: it exits `0` or `2` by those, as with `--rebuild`. The progress of source mutants no longer counts them, so its total is that of the estimate.

## [0.29.0] - 2026-12-22

### Changed

- **`--weakened-tests=auto` prioritizes instead of discarding unchanged-line mutants.** Under `--since`, the default `auto` mode no longer drops unchanged-line mutants that the edited test functions stopped reaching (for example when a boundary assertion and its call were deleted from a test). When unchanged-line checks fit within the cap (default `200`, or `--max-weakened-mutants`), `auto` runs all of them; when capped, it round-robins predicted-gap confirmations (changed-test and other) and changed-test runs before remaining unchanged-line mutants, keeping other sites eligible up to the cap while still reporting `skipped_reason: "capped"` and `evaluation: "partial"`. Sites that *no* current test reaches after a deletion remain outside current-trace weakened-test detection.
- **Narrowed-out counts and `evaluation: "partial"` for `--weakened-tests=changed-fns`.** Explicit `--weakened-tests=changed-fns` continues to narrow strictly to sites reached by edited test functions and now records `weakened_checks.narrowed_out_sites` and `weakened_checks.narrowed_out_mutants` in JSON (omitted when zero) and in text/Markdown summaries. When narrowing leaves zero runnable mutants (with no changed-line production sites or failures), the report now marks `evaluation: "partial"` (exit `0`, preserving baseline entries) instead of `"no_sites"`.

### Fixed

- **Empty-job narrowing and disabled unchanged probes under `--weakened-tests=changed-fns`.** Narrowing now also applies when unchanged-line candidates exist only as pre-job `NotEvaluated` ranges or disabled probes, excluding their counts and diagnostics from the narrowed scope instead of leaking into `mutants_not_evaluated` or forcing exit `3` (`no_mutants_executed`). Similarly, matching only a siteless (`Planned::Nothing`) unchanged site with zero scoped sites stays `partial` (exit `0`).
- **Cargo subcommand test isolation.** `started_by_cargo_as_one_of_its_subcommands` now ensures the freshly built `cargo-tmt` precedes `$CARGO_HOME/bin` on `PATH` and verifies `capabilities.tool_version`.

## [0.28.0] - 2026-12-12

### Added

- **Concurrent baseline binaries.** Use `--baseline-jobs N` to run up to N test binaries concurrently without isolating individual tests. The default remains one worker.
- **Compiler exclusions in text reports.** See the location, code and reason for up to five skipped entries and five rejected source edits without rerunning the campaign. The report includes the available compiler summary even when resuming a rejected source edit from a checkpoint.

### Changed

- **Rejected edits in JSON.** Reports include an optional `unviable_edits` array for compiler-rejected individual source edits. The existing `unviable_mutants` count also covers other rejection paths.
- **Conditional equality advice.** An unobserved equality may be unreachable, for example when a scheduler excludes the boundary job. Suggestions now state this condition. A successful survivor recheck confirms the test result only.
- **Indexed range coverage.** Runtime probes now skip potentially overloaded operators and field bounds on unknown receivers because they can run user code before the receiver. Use `--source-only` for source mutations of these ranges.

### Fixed

- **Workspace test ownership.** An explicit Cargo package name takes precedence over a matching directory name, so tests run in the correct package directory.
- **Checkpoint invalidation.** Changing an external dependency manifest now invalidates cached outcomes even when its Rust sources stay the same.
- **Source locations.** Probing a multiline `Option<T>` return type preserves line numbers in the rest of the file.

## [0.27.1] - 2026-12-11

### Fixed

- **Actionable errors for auto-discovered configuration**: When a discovered `tmt.toml` cannot be loaded, `cargo tmt` reports the file and original error and suggests `--no-config` to skip discovery or `--config <FILE>` to choose a Rust configuration. This helps nested Rust packages in mixed-language repositories recover when discovery finds a parent configuration for another TMT tool.

## [0.27.0] - 2026-12-07

### Added

- **`--weakened-tests <MODE>` and `--max-weakened-mutants <N>` for `--since` runs**:
  - Control unchanged-line weakened-test auditing with `--weakened-tests` (`auto` default, `changed-fns`, `all`, or `off`; `--no-weakened-tests` remains as an alias for `off`) and `--max-weakened-mutants <N>` (`>= 1`). Both keys are also supported in `tmt.toml` (`weakened_tests` accepts either a boolean or mode string, and `max_weakened_mutants` sets the integer cap).
  - `--weakened-tests=changed-fns` narrows unchanged-line weakened-test checks to sites reached in the current trace by the edited `#[test]` functions (plus unattributed worker threads) when every token-changing test hunk lies strictly inside a test function body in both the current and undone versions (without touching `#[macro_export]` definitions), falling back with a warning when edits touch shared helpers, attributes, or module-level code.
  - JSON reports now record `weakened_checks.skipped_reason = "capped"` when a mutant cap is reached, `weakened_checks.narrowed_to_changed_fns` when narrowing is active, and `analysis.weakened_tests_mode` / `analysis.max_weakened_mutants` when non-default.

### Changed

- **Default `--weakened-tests=auto` protects oversized diffs from runaway unchanged-line audits**:
  - Small diffs continue to audit every unchanged line as before. When unchanged-line weakened-test candidates reach at least 100 mutants and either dwarf scoped source mutants (`>= 10x`), exceed the cap, or estimate at 5+ minutes, `cargo tmt` now warns before running, automatically narrows to sites reached by the changed test functions when safe, and caps remaining candidates at 200 mutants (or `--max-weakened-mutants`).
  - Both capping and narrowing mark `evaluation: "partial"` (preventing `--write-baseline` from pruning unresolved entries) while keeping the normal exit-code gate (`0` or `2`, not `3`), and retain any weakened findings already proven before the cap even when sibling confirmation mutants are dropped. Pass `--weakened-tests=all` to disable auto-narrowing and the default cap.

## [0.26.0] - 2026-12-06

### Added

- **SARIF `tmtFindingId/v3` fingerprint**:
  - Tells apart findings of one kind at one site (the two bounds of a `clamp`, the other roundings, the elements of a literal set), which share their finding id, and is unique among the results of one rule within a run (a `weakened-test` result carries the fingerprint of the finding it is about). `tmtFindingId/v2`, the id baselines use, is unchanged.
- **A run that does not reuse a checkpoint says why**:
  - With `--checkpoint`, when the last run recorded was of other inputs, a note names the parts that changed (source, selection, tools) and the environment variables that were added, removed or changed. Values are not recorded: the checkpoint keeps a 16-bit digest of each variable, keyed with a random key stored beside it (mode 0600).

### Changed

- **`--since REV` must name one commit (or tree)**:
  - Ranges (`A..B`, `A...B`), exclusions (`^A`), blobs and option-like values are refused with exit `1` instead of being passed to `git diff` with a different meaning. Pass `$(git merge-base origin/main HEAD)` rather than a range.
- **Changed files that cannot be attributed are reported under `--since`**:
  - A changed `*.rs` file of the selected package that no followed module declaration or include leads to (and that no test, example or build target owns) is listed in `skipped` with reason `change_not_evaluated`, counted in `mutants_not_evaluated`, and named in the text and Markdown reports. The run exits `3` with `gate.reason` `unevaluated_changes`, even when every other mutant was killed or gaps were found, so it cannot pass as clean; `--list` still exits `0`. Use `--exclude-file` for files that are deliberately outside the build, such as compile-fail fixtures under `tests/ui/`. Under `--source-only`, a run whose only missing evaluation is a changed file gives `unevaluated_changes`; when mutants are missing too, `incomplete_evaluation` comes first. A file that both change detectors find is listed and counted once.
- **Git variables inherited from a hook or wrapper are ignored when reading the repository**:
  - `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, the `GIT_*_PATHSPECS` modes, `GIT_DIFF_OPTS` and `GIT_EXTERNAL_DIFF` no longer redirect or reinterpret `cargo tmt`'s own git calls; the repository is the one the workspace directory is in. Configuration injected through `GIT_CONFIG_*` still applies.
- **Config discovery stops at the project boundary**:
  - Auto-discovery walks up to the nearest workspace root or `.git` directory as before, but when neither exists above the target directory it now reads only the target directory instead of continuing to the filesystem root. A stray `tmt.toml` in a shared parent such as `/tmp` is no longer picked up; pass `--config <FILE>` to use a file outside the project.
- **Unmatched `[package.<name>]` sections are rejected**:
  - A section naming no package of the workspace used to be ignored, so `[package.my_crate]` for `my-crate` silently ran with defaults. It is now an error naming the section, the likely intended name and the workspace's packages. A config above the workspace root or passed with `--config` from elsewhere only warns about sections for unrelated packages.
- **`--emit-todos` and `--json-out` destinations are checked before the run**:
  - An existing `--emit-todos` path, a missing or unwritable directory, or a `--json-out` path that is a directory or symlink now exits `1` immediately instead of after the whole campaign. `--emit-todos` to an existing file fails even when the run would have had no findings. Passing the same file to both flags is an error, also when it is spelt two ways (`sub/../out` and `out`, or through a symlinked directory). The check leaves nothing behind: if it cannot remove its test file from the directory, that is an error naming the file. `--json-out` is never written through a symlink.
- **Markdown reports escape project text**:
  - Outside code spans, `--format markdown` and `--format markdown-summary` backslash-escape Markdown punctuation (for example `\[re-run: tests pass\]`, `tests::my\_test`), and a line containing a URL or `@name` outside a code span is shown whole as code. Rendered output looks the same; scripts matching the raw Markdown may need updating.
- **Mutant builds are bounded**:
  - With `--rebuild` or `--source-only`, a mutant build is stopped after ten times the longest build of the crate seen so far (at least two minutes) and reported as not evaluated. This applies to mutants, witnesses and changes undone by `--since`. A mutated loop in a procedural macro could make the compiler, and the campaign, run forever. The limit holds until cargo has exited, even if it closed its output earlier. Such a build, and any build of a mutant, a change undone by `--since` or a witness that ends without the compiler judging the code (killed, failed in cargo, or still answered with an earlier compilation after the retry), is counted in the new JSON field `failed_builds` (omitted when zero) and in `mutants_not_evaluated`, and the run exits `3` with `gate.reason` `incomplete_evaluation` in every mode, so a `--rebuild` run whose other mutants were killed cannot pass. A mutant that the compiler refuses is still unviable and does not block. Such a build also makes the evaluation `partial` and keeps the baseline from being pruned as after a complete run, even where no mutant is counted as not evaluated for it (an `--audit` source twin, an existing witness), and text, Markdown and SARIF (`failed_builds` in the run properties) show the count. A build counts as refused by the compiler only if the compiler gives an error at a file of the workspace, or at a file inside the work copy named by an absolute path, in whichever file it shows and with or without a code (a constant that no longer fits the array type of another module, a borrow-checker error). The error must also carry neither an I/O failure (`(os error ...)`) nor a crate that could not be loaded (`E0460`–`E0463`, `E0514`, `E0786`). Any other failed build (a linker error, a full disk, a file that could not be read, an error with no location or only in a dependency) counts as a failed build instead of a mutant the compiler refused, and so does a build whose output a helper process keeps open. Failed builds of a witness's distinguishing test and of the tests as they were are counted too.
- **Code of a global allocator is mutated by building**:
  - Bodies of the crate's global allocator get no runtime probes; their mutants are built from source with `--rebuild`, like other sites that cannot be probed. The allocator is recognised as `unsafe impl GlobalAlloc` by any path (`std::alloc::GlobalAlloc`, `core::alloc::GlobalAlloc`), under a name it is imported as (`use std::alloc::GlobalAlloc as Alloc`), and as any `unsafe impl` for the type of a `#[global_allocator]` static in the same file.
- **The library target is not a supported API**:
  - The `targeted-mutation` library exists for the `cargo-tmt` binary and its tests; its modules are hidden from the documentation and exempt from SemVer. The supported interfaces are the command line, `tmt.toml` and the JSON/JSONL/SARIF output.
- **Supported platforms are stated**:
  - Linux and macOS are supported and tested in CI. Windows is not supported: the code compiles there, but process-tree handling, leftover sweeping and `cargo nextest` runs are Unix only.

- **`explain --format json` always prints one object**:
  - The output is `{"schema_version": 1, "findings": [...]}` whether one or several findings match; before, one finding was printed as an object and several as an array.
- **`--emit-todos` is not written by a run that failed or was interrupted**:
  - When the run, or any member of a workspace run, fails (exit `1`) or is interrupted, no stub file is written and stderr says why (`the run failed; skipped writing FILE` / `the run was interrupted; skipped writing FILE`). A workspace in which one member failed used to get stubs for the other members; the file is never overwritten, so a partial one made the same command refuse to start on the rerun.
- **A report or stubs written over a baseline are refused before the run**:
  - `--json-out`, `--emit-todos`, `--write-baseline` and the baseline in effect (from the command line, `tmt.toml`, or the `[package.<name>]` sections of the members that run) must name different files, hard links included; the run exits `1` before it starts otherwise. Two names in one directory that differ only in letter case are refused as well where the directory ignores case (the macOS default). `--baseline FILE --write-baseline FILE`, the way a baseline is updated, is still allowed. `--write-baseline b.json --json-out b.json` used to replace the new baseline with the report.
- **A refusal without a compiler error code is confirmed**:
  - A proc macro that reports a failure of what it depends on (an online `sqlx::query!` that cannot get a database connection) does so as a compile error at its call, and every mutant built meanwhile was counted as unviable, so the run could exit `0`. A mutant whose refusal includes an error without a code is now unviable only after the code without the change has built and the mutant has been refused again with the same errors; otherwise the build is a failed build, the mutant is not evaluated and the run exits `3`. An error that the unchanged code gives too is remembered for the run, so later builds that meet it cost no extra build. A refusal whose errors all have a code (a type error, a constant that no longer fits) is taken as before, without extra builds.
- **`checkpoint.jsonl` is compacted when it is opened**:
  - The log was only ever appended to, so a work directory reused across changing settings grew and was replayed whole on each run. Opening it now keeps the last record of every phase, the last run and its completion, written to a staged file and renamed into place; the log keeps its permissions.
- **Mutants of a compound assignment, and code in closures of a `static`, are evaluated without `--rebuild` more often**:
  - `x ^= x >> 33`, `self.pos += self.peek_len()` and other compound assignments whose value reads the place assigned to are probed (the value is evaluated first, as the language does for primitives). Closures, `async` blocks and nested functions inside a `const` or `static` initializer (`LazyLock::new(|| ..)`) are probed like other code, except in a file that defines a global allocator. A compound assignment that is part of a larger expression, or whose value could re-point the place, is built from source with `--rebuild`.
### Fixed

- `--write-baseline` kept only one of two findings at one place (both bounds of a `clamp` that no test leaves): the baseline it wrote reported the other as new on the next run. One entry now accepts the survivors of both.
- A build in which a macro reported a failure of the system (`(os error ..)`) beside ordinary errors of the code it did not generate counted the mutant as unviable; it is a failed build (exit 3).
- With `--rebuild`, a site built from the source could be given the mutants kept for another site's probes when their numbers met (a module shared by several targets).
- An interrupted `--rebuild` run did not count the mutants of a probe that did not compile as not evaluated.
- `--json-out`, `--emit-todos` and `--write-baseline` are refused with `--checkpoint` when they name `checkpoint.jsonl` or `checkpoint.key` of the work directory.
- A baseline trace whose last line was cut short is refused like a mutant's.
- A refusal without an error code is confirmed when the mutant's second build shares one such error with the first (cargo stops the other targets when one fails, so the sets differed from build to build and the mutant counted as a failed build).
- A run with `--checkpoint` that gave up because the tests could not be put back no longer marks its campaign complete.
- The summary of `--write-baseline` counts preserved entries, not IDs.

- **Source mutants judged by an earlier build**:
  - With `--rebuild` or `--source-only`, cargo decides by modification times whether to recompile and succeeds either way. On a file system that keeps whole seconds (HFS+) or after the clock was set back, a written mutant could be left uncompiled and judged by the previous mutant's binary, and with `--checkpoint` the wrong verdict was stored. Every write is now made newer than every build seen so far, cargo's report of reused units is checked after each build, and a mutant that is still not rebuilt after one retry is reported as not evaluated. The same check now covers the changes that `--since` undoes (alone and together) and the build of the tests as they were. It also covers every target that compiles the changed file, including another package's that includes it through `#[path]` under `--also-test`. A change undone that could not be shown rebuilt is reported as not evaluated instead of as an `UNTESTED CHANGE`.
- **Modules declared inside a macro invocation are analysed**:
  - `mod name;` in `cfg_if! { .. }` or any macro that passes items through is now followed, so such files are mutated and their changes are seen by `--since`.
- **`--since` compares with the commit `REV` named when the run started**:
  - `REV` is resolved once and what changed is read once for the whole run, so every package of `--workspace`, and the shard preview and runs, use the same changes; a commit or branch move during the run no longer causes missed or invented `UNTESTED CHANGE` findings. A file whose copy is not the text the changes were read from is reported as not evaluated, and none of its lines is analysed as changed or put back as an earlier test. This covers a file edited after the changes were read (while the run was starting, or while an earlier package ran), including an edit made and undone or a line added above a removed one; an untracked file edited since; and a Rust file created since and not ignored by git. A file that an earlier run instrumented is read once per run, so what is checked is what is analysed, undone and built. Files matching `--exclude-file` and unchanged files that are not UTF-8 are not checked. A `*.rs` file that git stores through a filter or the `ident` attribute never matches its stored text and is therefore always reported as not evaluated; line-ending conversion is handled. A changed file that is deleted while the run goes on is reported as not evaluated, unless it is in another member's directory. Tests that the package reaches outside its directory (through a `#[path]` into a shared directory) are checked like those inside it. A file reached through a symbolic link is checked at the path it really has, and a tracked symbolic link to a directory no longer makes `--since` fail; a change that the package compiles through a link, under another path, and a changed tracked symbolic link (retargeted, made or replaced) in the package's directory or on the way to a file the package compiles, are reported as not evaluated. A git submodule that cannot be read is reported by the package whose code or tests reach into it. Only regular files of the workspace are read for untracked files, so a named pipe no longer hangs the run.
- **`--since` no longer drops changes because of git settings**:
  - `diff.renames=copies` (a copied file is new in all its lines), `diff.submodule`, `diff.ignoreSubmodules`, `GIT_LITERAL_PATHSPECS`/`GIT_GLOB_PATHSPECS` and `GIT_DIFF_OPTS` no longer change the analysed lines.
- **Changes inside git submodules are seen by `--since`**:
  - They are read in the submodule against the commit the outer repository records at `REV`; when that commit is not available the submodule is reported as not evaluated. A submodule that cannot be read is also reported when the package reaches into it by a `#[path]`, wherever it is.
- **Files included from `CARGO_MANIFEST_DIR` are analysed**:
  - A file reached by `include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/x.rs"))` is now mutated, and under `--since` its changes are analysed and tried undone; it was neither analysed nor reported. A changed file that the package's own code compiles is never excused as belonging to a test or example target. Packages that share a target root each include from their own manifest directory. `std::include!`, `core::include!` (and `::std::…`), and the same paths for `include_str!` and `include_bytes!`, are followed like `include!`. When the package's code includes a file named by an expression that cannot be followed (other than one starting from `OUT_DIR`), every changed Rust file that is not analysed is reported as not evaluated, whoever else compiles it: a test target, a test module, or another package. Shared target roots use each package's manifest directory also when the earlier tests are rebuilt from the revision.
- **A test-only change inside a git submodule is test-only**:
  - The submodule's own changed commit is no longer counted as a production change when its files could be read, so earlier tests that fail against unchanged code are reported as `previous_tests_failed` (exit `3`).
- **`mutants_not_evaluated` counts an unattributed change when it is the only one**:
  - Before, the count stayed `0` though the run exited `3` with a `skipped` entry.
- **Earlier tests under `--lib`**:
  - A changed test in a target or module the build leaves out (such as `src/main.rs` under `--lib`, or a module behind a disabled feature) no longer skips the weakened-test check or ends the run with exit `1`.
- **`--since=--output=FILE` can no longer make git write a file**, and a failure to read a file at `REV` is an error instead of "the file did not exist".
- **Panic on very wide input gaps**:
  - A comparison of two 64-bit values tested far from its boundary can let through more than `u64::MAX` mutants, and `--json-out`, `--format jsonl`, `--workspace --format json` and `--format sarif` exited `101` with no report. `survivor_count` is now always a JSON number that stops at `18446744073709551615`; when the total is larger, the exact value is given as the decimal string `survivor_count_exact` (`survivorCount` / `survivorCountExact` in SARIF). `cargo tmt explain` shows the exact total.
- **Markup injection in Markdown reports**:
  - A backtick in a string literal could end the code span around a survivor description and let `</details>`, links or `<img>` from the analysed source into `$GITHUB_STEP_SUMMARY`. Source text can no longer leave its code span or become markup in either Markdown mode, including in table cells. A backtick in source text also no longer ends the code span around a mutant description, a suggestion, a witness, a reverted change or a test's changed behaviour early, in text output as in Markdown: spans use a longer fence. Sanitizing a report no longer removes a backtick inside an escape sequence or joins the backticks on either side of a removed control character (U+FFFD is put between them).
- **Report lost when `--json-out` failed**:
  - If the file could not be written at the end, the run exited `1` before printing the stdout report. The report is now printed first and the error follows on stderr.
- **Silent `--format jsonl` failures**:
  - A failing run wrote its error only into the stdout record; it is now also printed on stderr.
- **A closed terminal left tests running**:
  - `SIGHUP` and `SIGQUIT` ended `cargo tmt` without stopping its tests, which run in process groups of their own, kept running without a timeout and held the work directory's lock. Both now stop the run like `SIGTERM` (an ignore inherited from `nohup` is kept). On Linux, the direct children are also stopped when `cargo tmt` is killed outright. A hangup that arrives while the handlers are being installed is no longer lost on macOS, the BSDs and Linux x86, x86_64, aarch64, arm and riscv64; on other Linux architectures `SIGHUP` and `SIGQUIT` are still briefly ignored during installation, and one that arrives then is lost. A process started by cargo or by a short command (`cargo metadata`, a test listing) can no longer keep the run waiting by holding that command's output open: after the command ends its output gets 5 seconds, then the command fails; signals are still handled while it waits. A signal while the baseline waits for its lock no longer loses the report: only the baseline is left unwritten, and the exit code is 128 + signal.
- **Unrelated processes stopped by the leftover sweep**:
  - The sweep stopped any process of the same user that had the run's mark file open, such as a file watcher or indexer. Only holders of the run's locked open description are stopped now. A run whose own process cannot lock its mark file (somebody else holds a lock on it) is not started, so the sweep never takes that holder for a leftover. On macOS, a process that locked and unlocked the run's mark file itself while keeping it open can still be listed as a holder. Only holders that started at or after the run's own process are stopped, which excludes a process that locked the mark before (the macOS case above) and most older processes. On Linux, start times are kept in clock ticks, so a process started in the same tick just before the run is not excluded. On macOS they are wall-clock times, so after the clock is set back during a run, a process the run left can look older than the run and be left running. The marks directory is private (0700) and each mark is 0600. The mark is opened read-write so that NFS can lock it; if locking a run's mark fails with `ENOLCK`, that run is not watched for leftovers, and one warning says so.
- **Deadlock with an instrumented global allocator**:
  - A probe reached from the crate's `#[global_allocator]` re-entered the runtime while it was allocating and hung the test run. A probe entered while the runtime is already working on the same thread now takes the original path and records nothing.
- **`iN::MIN.abs()` under non-default profiles**:
  - Whether `MIN.abs()` differs from its mutant was decided by `debug_assertions` as a proxy for overflow checks; with `overflow-checks = true` and `debug-assertions = false` a killable mutant could be planned as surviving. It is now counted as differing in every profile.
- **`!=` guards on types whose equality and order disagree**:
  - A boundary gap inside `if a != b { .. a < b .. }` was dropped as unreachable for any operand type. It is now dropped only for primitive operands, where `!=` and the order agree. A primitive's name that the file gives to a type of its own (`type f64 = Release;`, `use model::Release as u32;`, a struct, enum, union or trait of that name, or a type parameter `fn f<u32: Ord>`) no longer counts as primitive. For floats only the operator with the other treatment of "equal" is no mutant: the gap between the differences the tests gave is still reported. Inside such a guard on floats, the finding no longer names the operator with the other treatment of equal (`>=` for `>`) and no longer asks for equal operands; it asks for differences that tell each remaining threshold shift apart. Float threshold shifts that round to zero, or that no possible difference tells apart, are never named, and the difference asked for is one that tells the shift apart (the shift itself where half of it rounds to zero). A primitive name given as a raw identifier (`type r#f64 = ..`) also counts as shadowing. Next to a float literal, the value asked for is an operand value of the literal's type (rounded to `f32` for an `f32`-suffixed literal) that the original and the mutant tell apart. The printed threshold of such a mutant and the value asked for are the values that were checked, printed in the literal's type.
- **`--write-baseline` left a lock file in the source tree**:
  - `.<name>.tmt-lock` was created beside the baseline and never removed. On Unix the baseline's directory is locked instead, and no file is left. Where a `.<name>.tmt-lock` already exists (left by 0.25.2), it is locked as well, so a 0.25.2 run and a 0.26.0 run do not write the same baseline at once. A writer that cannot open the baseline's directory now fails instead of taking a different lock. A run stopped while it waits for the lock writes nothing. The lock beside the baseline is used only when the file system cannot lock directories (some NFS setups); any other failure to lock the directory, such as a denial by AppArmor, fails the write. A 0.25.2 run that creates `.<name>.tmt-lock` after a 0.26.0 run looked for it is not excluded; do not run both versions on one baseline at once.
- **The published crate's tests did not compile**:
  - The unit tests read tables under `tests/data`, which the package left out. They are now packaged, and `cargo test --lib` passes on the crate as published.
- **`cargo tmt explain --help`** no longer states the default format twice.

- **A full `--write-baseline` for one package kept only that package's entries**:
  - Rewriting a baseline shared by several packages with `-p pkg_a` and no line scope removed entries without a package (version 2 files, or version 3 entries written without one) together with their hand-written reasons, and stamped the file as `pkg_a`'s, so the next `-p pkg_b --baseline` run was refused. Such entries are now kept unless the package is the only member of its workspace and the file holds no other package's entries. Several entries with one id (different guards or reasons) are all kept, also when one of them is found again; a package's own entry takes precedence over one without a package; a partial run that moves an entry to the package keeps the survivors it accepted; and an entry moved to the package is no longer counted as removed.
- **The baseline is replaced durably and keeps its permissions**:
  - The new file is written and synced before it is renamed over the old one, its directory is synced, and the mode of the existing file is kept (it became the default mode).
- **Suppressed weakened findings leave SARIF and JSON**:
  - A weakened-test finding suppressed by `// tmt:ignore` or `--baseline` no longer stays as a `weakened-test` SARIF warning or an entry of the JSON `weakened` array; `weakened` now has exactly `weakened_checks.weakened` entries.
- **Markdown shows what the audit found**:
  - The Audit section lists where the all-tests re-run disagreed and what each source rebuild disagreement was, the notes give the surviving mutants not reported as findings, and the Suppressed line names the baseline, as the text output does. Skip reasons are spelled as in JSON (`requires_source_rebuild`, not `RequiresSourceRebuild`).
- **`explain` names the test a witness was found in**:
  - The witness and the suggested assertion say which test makes the call, at which line and column, and that the result is to be compared there.
- **Read-only source trees**:
  - A source file without write permission (a Perforce workspace, a snapshot made read-only, a vendored tree) ended the campaign with `Permission denied` when its copy was instrumented. The copy the run writes is now writable by its owner; copies it does not write keep the user's permissions. A copy that is a hard link to the user's file is replaced before it is written.
- **Probes that did not compile on common code**:
  - A compound assignment whose value reads the assigned place gave a borrow error, and an unrelated inner site was disabled for it. A `trim`, `trim_start` or `trim_end` on a temporary (`f(s.to_lowercase().trim())`) did not compile in edition 2024 and lost its mutants. An assignment that initialises a `let` declared without a value was offered for deletion, and the resulting error disabled another site. None of these needs a repair round now.
- **Source mutants after a cast**:
  - Replacing an operator by `<` or `<<` right after a cast (`i as usize >= n`, `x as u64 >> 8`) gave code the compiler reads as generic arguments, so the mutant was unviable and the gap was never reported. The cast is now put in parentheses.
- **Statements and blocks marked `#[cfg(test)]` or `#[mutants::skip]`**:
  - Only items, arms, fields and `let`s were left out; a marked statement, block or expression inside a production function was mutated and reported.
- **`--rebuild` counted and reported a site twice**:
  - When one probe of a site could not be evaluated (a timeout under `-j` with `--timeout-recheck none`), all of the site's mutants were built from source on top of the probes that had run. Only the mutants standing for the probes that were not evaluated are built now.
- **A failed build after the weakened-test check lost the whole report**:
  - When the crate could not be rebuilt with its current tests, the package ended with an error. It now gives a partial report: the build is counted in `failed_builds`, the phases that follow are not evaluated, and the run exits `3`.
- **A compound witness with a component that times out alone** was dropped without being counted; the timeout now counts as that component being found out.
- **A refused build quoting `(os error ` in its source**:
  - The failure of the machine was looked for in the compiler's rendered output, which quotes source lines, so a type error on a line containing that text was counted as a failed build (exit `3`) instead of an unviable mutant. Only the compiler's messages and notes are read.
- **A panicking worker stops the campaign at once**:
  - A panic in one worker was only reported after the other workers had run every remaining job. It now stops the pool and ends the run with an error.
- **A mutant's effect trace that could not be read whole**:
  - A trace that was missing, empty, cut off or held a malformed line was compared all the same, and every site the baseline had reached was reported as no longer running. Such a trace is not compared, and the finding then says nothing about the mutant's effects.
- **`--git-index` in a repository declared safe through injected configuration**:
  - Reading the user's repository dropped `GIT_CONFIG_COUNT`/`GIT_CONFIG_PARAMETERS`, so a container that passes `safe.directory` this way failed with `dubious ownership`. The disposable repository in the working copy is still run without the injected configuration.
- **A backslash in a file name on Unix**:
  - `src/a\b.rs` and `src/a/b.rs` were taken for one file when scoping lines; a backslash is a path separator only on Windows.
- **A `TMT_MUTANT` value the runtime cannot read** ends the test run as not evaluated instead of running the original code and counting a survivor.
- **A child made by `fork` records nothing and allocates nothing before `exec`**:
  - A probe reached in `pre_exec` could grow the thread's tables, or wait for ever for the parent's initialisation, in a child whose allocator is not made for `fork`. A child of a process that had not yet reached any probe still initialises the runtime as a process of its own.
- **Memory of traced test threads**:
  - A thread's tables were as long as the highest site id it recorded (about 11 MB at site 100 000, allocated and zeroed by every test thread); they are kept in pages of 64 sites.
- **Rounding witnesses**:
  - A suggested input whose product overflows the type it is computed in is no longer suggested (the original would panic on it), and the inputs are taken only from calls in `#[test]` functions, not from calls in other code. `debug_assert!` and `debug_assert_ne!` count as assertions everywhere.
- **The exit code of an interrupted run is the signal's on every output path**:
  - A single-package run stopped by a signal while its report could not be written (`cargo tmt | head` and Ctrl-C) exited `1` instead of `130`/`143`; a signal that arrives while the report is being written now also decides the exit code in workspace and JSONL runs.
- **JSONL runs**:
  - A failed run no longer says `no findings` for `--emit-todos`; a workspace run gives the resume hint when only a `[package.<name>]` section turns `checkpoint` on; a record that cannot be written is reported on stderr also when the run was interrupted.
- **A FIFO in place of `tmt.toml`, a `--from` file or a work-directory lock file no longer blocks on Linux on arm, riscv64, powerpc64, s390x, loongarch64, mips, sparc and other architectures**:
  - The `open(2)` flags that refuse FIFOs and symlinks were only known for x86, x86_64 and aarch64 there. The same table now gives the interrupt wake pipe its flag, so waits are woken by a signal on those architectures instead of polling.
- **`--help` lists the exit codes 129, 130, 131 and 143** and the order in which the exit codes apply.
### Documentation

- The README lists every interrupting signal (`SIGINT`, `SIGTERM`, `SIGHUP`, `SIGQUIT`) with its exit code, and the trace format notes describe the `S` and `C` records. CONTRIBUTING's release steps include `cargo test --locked --test docs` and `formal/check.sh`.
- The README option reference now lists `--lib`, `--bins`, `--test`, `--test-filter`, `--json-out`, `--stage-external` and `explain --format`, and the examples show the `reached by:` and `id:` lines. `CHANGELOG.md` has the missing sections for 0.25.0 to 0.25.2.
- `domain_equivalent` in the planner is proved in Lean but not used by the planner; the 0.13.0 entry listed it among applied optimizations.

## [0.25.2] - 2026-12-06

### Fixed

- **Tracked sources under `node_modules` and `target` directories**:
  - The Git-visible work copy no longer drops tracked Rust files by directory name (for example `src/node_modules/rules.rs`); what is copied follows `.gitignore`. Copies made without Git (`--all-files`, non-Git directories, symlinked directories) leave out `node_modules` only at a JavaScript package root.
  - The repair cache hashes every file of an external dependency except `.git` and build output directories marked by `CACHEDIR.TAG`, and follows symlinks with cycle protection, so a change under `src/target/` or a retargeted link invalidates the cache.
- **`--exclude-file` with glob characters in a real file name**:
  - A pattern that names an existing file (such as `src/rule?.rs`) excludes only that file instead of also matching `src/rule1.rs`; patterns that name no existing file are still globs.
- **Process-group cleanup after a test process exits**:
  - On Unix the exit of a test process is detected before it is reaped, so its process group is signalled while the group ID is still held and cannot have been reused.
- **Interrupting during `--wrapper-grace`**:
  - The first `SIGINT`/`SIGTERM` during a wrapper grace period now ends the wait within two seconds and prints the partial report, instead of waiting for the whole grace period.

### Changed

- **Documentation**:
  - The minimal CI setup in `README.md` uses `git merge-base "origin/${BASE_REF}" HEAD` for `--since`, and the `--test-wrapper` section explains reporting "unable to run" by deleting `$TMT_UNABLE`.

## [0.25.1] - 2026-12-05

### Added

- **Initial time estimate**:
  - Before mutant evaluation starts, `cargo tmt` prints an estimate of the remaining time to `stderr`, derived from the measured baseline build and test times and the number of mutants still to evaluate (those reused from a checkpoint or not built under the active `cfg` are not counted). `--quiet` suppresses it.

### Fixed

- **Early `--lines` validation**:
  - For a single package, an unmatched or out-of-range `--lines` specification is rejected before the work copy is made, as it already was for workspaces.

## [0.25.0] - 2026-12-05

### Added

- **`--no-weakened-tests` and the `weakened_tests` config key**:
  - With `--since REV`, skips the audit of tests weakened since `REV` and restricts the run to the changed lines.
- **`weakened_checks` breakdown in reports**:
  - JSON, JSONL, text and Markdown reports show how the weakened-test audit went (`sites`, `evaluated`, `killed`, `weakened`, `suppressed`, `incomplete`, `pending_comparison`, `not_evaluated`, `skipped_reason`), and progress output separates scoped mutants from weakened-test checks.

### Changed

- **Weakened-test audit builds lazily**:
  - The tests of `REV` are restored and built only when a candidate outside the changed lines survives the current tests, so a run without such survivors needs one build. The audit stops early when the earlier tests are incompatible, fail or time out.
- **Earlier tests that fail without a production change are reported**:
  - When only tests changed since `REV` and the earlier tests fail, cannot be built or time out, the run is recorded as incomplete and exits with code `3` instead of treating the earlier tests as incompatible and exiting `0`.

### Fixed

- **Accounting of interrupted and incomplete audits**:
  - Candidates that were not compared with the earlier tests (after `SIGINT`/`SIGTERM`, an "unable" result or a pending comparison) are counted as such and are no longer reported as gaps or as weakened tests; a run with comparisons still pending exits with code `3`.
  - `--checkpoint` no longer records transient "unable" results or timeouts awaiting a serial recheck.
- **Production-change detection for `--since`**:
  - Whether production code changed since `REV` is decided from the Cargo targets and module graphs of both revisions, including `#[path]` modules, `include!`-family macros and non-Rust inputs, with renames disabled.

## [0.24.0] - 2026-12-02

### Added

- **`--json-out <FILE>` dual output**:
  - Writes machine-readable JSON reports to a file alongside any stdout format (such as `--markdown-summary >> "$GITHUB_STEP_SUMMARY"`), matching the minimal CI workflow in `README.md`.
- **Structured `gate` summary in JSON reports**:
  - JSON reports now record the effective gate policy (`ignore_likely_equivalent`, `actionable_findings`, `ignored_likely_equivalent`, `exit_code`, `reason`) so CI verdicts can be reproduced from saved JSON alone.

### Fixed

- **Baseline survivor-level matching and safe partial/incomplete updates**:
  - v3 baseline matching now checks recorded `survivors` and refuses to suppress newly surviving mutants at an already-accepted site (preserving backward compatibility with v2 ID-only baselines).
  - Partial test selection (`--test-filter`, `--include-test`, `--exclude-test`, `--test`, `--test-target`, `--lib`, `--bins`) and incomplete evaluations (`Partial` / `NoMutantsExecuted`, including timeouts and uncompared survivors) now preserve existing baseline entries and previously accepted survivors on the same ID instead of pruning them as resolved.
  - Fixed `preserved out of scope` accounting so re-detected findings are not double-counted as preserved.
- **Nextest timeout classification**:
  - `cargo nextest` exit code 100 runs are now inspected for `TIMEOUT` vs `FAIL` in both mutant and baseline paths, classifying pure timeouts as `Outcome::Timeout` (`mutants_timed_out`, `evaluation: partial`, exit 3) to match the Cargo runner.
- **Strict target selection, virtual-workspace features, and same-name dependencies**:
  - Validates every `--test-target`, `--test`, and `--include-test` selector before and after build, reporting missing `required-features` and hinting `test = true` for non-test `example`/`bench` targets.
  - Recognizes unqualified `-F <feature>` on selected members of virtual workspaces so builds stay `selected_targets` instead of falling back to `package_wide`.
  - Resolves `--dependents` using manifest/dependency paths to exclude same-name external path and registry dependencies, accepts `-p <name>@<version>`, and passes unambiguous `name@version` specs to Cargo on name collisions.
- **Git diff attributes on Rust sources**:
  - `--since` passes `--text --no-textconv -- '*.rs'` to `git diff` so `.gitattributes` `-diff` settings cannot silently hide changed Rust lines.
- **False-positive reductions and diagnostics**:
  - Suppresses unreachable `lhs == rhs` equality proposals and `<`↔`<=` / `>`↔`>=` mutants directly inside pure `if lhs != rhs { return ...; }` guards (excluding `Deref`).
  - Stops emitting impossible `INPUT GAP` findings for zero-argument constant `true`/`false`/`None` functions.
  - Detects when a `--since` revert removes runnable baseline tests (across libtest, isolated tests, and nextest) and marks the revert as not evaluated instead of a survivor.
  - Warns when `--source-only` executes 0 runnable tests (suggesting `--doc` when doc tests exist), warns when a `--error` expression fails to compile at every candidate site, and names the specific conflicting flag for `--test-tool nextest`.
- **Consistent stdout I/O error handling and Windows compatibility**:
  - Unified all stdout renderers (text, JSON, JSONL, SARIF, Markdown, Markdown summary, and `explain`) to return I/O errors and exit 1 instead of panicking with exit 101 on broken pipes or full devices.
  - Guarded Unix-only symlink tests with `#[cfg(unix)]`, normalized `/` vs `\` in `explain` location queries, and normalized Windows verbatim `\\?\` paths and drive letter casing in `BuiltSources`.
- **Tooling & CI hygiene**:
  - `eval/past-fixes.sh` now names per-run artifacts by both commit and package and records relative paths in `summary.tsv`.
  - Fixed ShellCheck `SC2013` in `.github/workflows/ci.yml`, aligned `formal/README.md` PICT coverage orders with checked-in tables, and relaxed fixed PICT row-count assertions.

## [0.23.0] - 2026-12-02

### Added

- **Machine-readable `capabilities` section in JSON reports**:
  - Single-package, workspace, JSONL, and `--list --format json` outputs now include `capabilities` (`tool_version`, `test_tool`, `operand_recording`, `threshold_synthesis`, `reachability`), accurately reflecting active probe capabilities vs `--source-only` / `--list` runs.
- **Structured SARIF 2.1.0 `result.properties` and `columnKind`**:
  - Finding results in SARIF 2.1.0 now emit structured `properties` (`kind`, `findingId`, `item`, `code`, `survivors`, and variant-specific fields such as `survivorCount`, `verified`, `observed`, `addTests`, `tests`, `effects`, `effectsOf`, `witness`, `likelyEquivalent`, `changeSince`, `advice`) and declare `"columnKind": "unicodeCodePoints"` on every run.
- **Reaching tests on `INPUT GAP` diagnostics**:
  - `Finding::InputGap` now records reaching test names in `tests` and displays `reached by: ...` in text, Markdown, SARIF, and `--emit-todos` outputs.
- **Enhanced `--emit-todos` traceability**:
  - Generated `#[test] #[ignore = ...]` stubs now embed `[<finding-id>]` in the ignore/todo message and emit `// Source test: <test> (<file>:<line>:<col>)` when a verified witness records the calling test location.
- **Minimal CI setup guide**:
  - Added a copy-pasteable GitHub Actions workflow in `README.md` combining `--since`, `--baseline`, `--markdown-summary`, and `--json-out` (passing `github.base_ref` safely via `env:`).

### Fixed

- **Literal-preserving whitespace normalization in `finding_id` / `report::location`**:
  - `report::one_line` now preserves horizontal whitespace inside Rust string, byte-string, C-string, raw-string, and char/byte-char literals while ignoring quotes inside line and nested block comments, preserving lifetime handling (`'a`, `'static`), and using an injective single-line encoding for raw literal newlines so distinct literals never collide in `finding_id`.
- **Baseline v3 metadata guard and safe unscoped partial updates**:
  - `Baseline::check_in_package` now validates non-empty v3 metadata (`kind`, `file`, `item`, `code`) when an ID matches; mismatched entries are not suppressed and emit a warning to stderr.
  - Partial `--write-baseline` updates only migrate preserved unscoped entries when the existing baseline is already scoped to that single package and metadata matches, preventing cross-package suppression loss or mismatched reason transfer.
- **`--audit` bypassing `--checkpoint` cache reuse and public `checkpoint_reused` accounting**:
  - `--audit` all-tests survivor re-runs and source-build comparison twins now always execute live without reusing or writing checkpoint records.
  - `Report.checkpoint_reused` now counts only evaluated public mutants (excluding audit twins, `candidate.existing` witness trials, `Unable`, `Inapplicable`, `Unviable`, and unconfirmed timeouts), preserving `checkpoint_reused <= mutants_run`.
- **SARIF 2.1.0 `startColumn` and empty `partialFingerprints` compliance**:
  - Omits `region.startColumn` when `column == 0` and omits `partialFingerprints` when `id` is empty.
- **Standalone witness `tmt:ignore` diagnostics**:
  - Standalone witness evaluations and kills are now recorded in `evaluated_lines` and `killed_by_loc` so unused `// tmt:ignore` warnings fire on lines containing only standalone witness candidates.

## [0.22.1] - 2026-12-01

### Fixed

- **Cargo manifest (`Cargo.toml`) file-argument diagnostic**:
  - Passing a `Cargo.toml` file (including symlinked manifests) as the target path in single-package or `--workspace` mode now reports that it is a Cargo manifest file and suggests passing its parent directory instead of advising `--lines`. Regular `.rs` files continue to suggest `--lines`.
- **Actionable `0 sites` / `0 source candidates` empty-scope diagnostics**:
  - `Evaluation::NoSites` and `--list` with zero candidates now explain in text, Markdown, and compact Markdown summary outputs whether active scope filters (`--since`, `--lines`, `--exclude-file`, `--shard`), skipped/unparseable sources (pointing to `--json`), or an absence of mutable Rust sites in the package's targets caused the empty result.
- **Streamed `--list` text output with stdout error propagation**:
  - Streams `--list` text output through `Write` instead of buffering the full listing in memory, and propagates write/flush failures to exit code `1` with an error message on stderr.

## [0.22.0] - 2026-12-01

### Added

- **Compact PR summary (`--markdown-summary` / `--format markdown-summary` / `format = "markdown-summary"`)**:
  - Renders the package summary, per-file table, and unreached-file list up front while folding detailed findings (and `--show-unreached` sites) inside `<details>` blocks, escaping raw HTML tags outside CommonMark code spans so source literals cannot break out of folded sections.
- **Opt-in `likely_equivalent` gate flag (`--ignore-likely-equivalent` / `ignore_likely_equivalent = true`) and distinct summary tally**:
  - Keeps the strict default (exit `2`) while showing a distinct `(N likely-equivalent)` tally in text and Markdown summaries.
  - `--ignore-likely-equivalent` acts only on the exit-code gate, excluding single-edit, non-weakened `likely_equivalent` findings while never ignoring weakened tests or bundled multi-edit findings (and preserving exit parity for suppressed weakened findings).
- **Stable Finding IDs in text reports and `file:line` lookup in `cargo tmt explain`**:
  - Default text output now prints `  id: <finding-id>` for every finding so users can copy-paste directly into `cargo tmt explain`.
  - `cargo tmt explain` now resolves `file:line` (in addition to exact `id`, `file:line:column`, and unique `id` prefix) and disambiguates multiple findings on the same line (including ID-less findings at different columns) with site, kind, and ID candidates.
- **SARIF `untested-change` rule**:
  - Added a dedicated `untested-change` SARIF rule for `UNTESTED CHANGE` findings from `--since` instead of collapsing them into `survivor`.
- **Checkpoint reuse visibility**:
  - Reports actually-applied cached outcomes in `Report.checkpoint_reused` (omitted when `0`), text/Markdown summaries (`N reused from checkpoint`), and stderr progress notices on resume.

### Fixed

- **SARIF relative URI validation and dot-segment normalization**:
  - `sarif_uri_for` now normalizes `.` and `..` segments, joins prefixes without trailing `/` safely, and rejects absolute POSIX paths, Windows drive letters, UNC paths, Windows root-relative paths, and root-escaping `..` segments instead of emitting invalid relative URIs.
- **Progress ETA accuracy on `--checkpoint` resume**:
  - Excluded instantaneously-replayed cached checkpoint outcomes from the execution rate used to estimate remaining time (`Progress::complete_cached`), preventing artificially low ETAs before real mutant runs complete.

### Documentation

- Documented exact exit-code precedence (`130`/`143` > `1` > `3` incomplete source/recheck run > `2` gaps > `3` no mutants executed > `0`) along with `--markdown-summary`, `--ignore-likely-equivalent`, and `explain file:line` in `README.md`.

## [0.21.0] - 2026-12-01

### Added

- **Markdown output (`--format markdown` / `format = "markdown"`) and unreached-file summaries**:
  - Added GitHub-flavored Markdown rendering for single-package runs, `--workspace` runs (including interrupted-between-members banners and member errors), `--list`, `--show-unreached`, `partial`/`no_sites`/`no_mutants_executed`/`interrupted` states, `audit`, and `unstable`, with a per-file summary table whose counts strictly match text and JSON totals.
  - Files whose instrumented sites are all unreached by tests are recorded in `unreached_files` and summarized in one line (`Unreached file: <file> (<N> unreached sites; consider --exclude-file)`) while keeping `--show-unreached` backwards-compatible.
- **`cargo tmt explain <ID> [--from FILE]` subcommand**:
  - Inspects a single finding (or all findings sharing an ID at a multi-variant site) from single-package JSON, workspace JSON, JSONL, or piped stdin with bounded 16 MiB reads, Unix `O_NONBLOCK | O_NOFOLLOW` regular-file verification, prompt `SIGTERM` termination while waiting on stdin, total `survivor_count` reporting, and a copy-pasteable `// tmt:ignore[...]` directive.
  - Resolves selectors in strict priority (`finding.id` exact match > `file:line:column` site > unique `finding.id` prefix) and preserves legacy `cargo tmt explain [ANALYSIS_FLAGS]` when a local `explain/` directory exists.
- **Safe Rust test stub generator (`--emit-todos <FILE>`)**:
  - Emits syntactically valid Rust `#[test] #[ignore]` stubs (`todo!("{}", ...)`) for findings using exclusive file creation (`O_CREAT | O_EXCL`), refusing to overwrite existing files or symlinks and skipping file creation when there are zero findings.
- **Mutation-scoped `// tmt:ignore[kind@COL:mutation]` and enhanced directive diagnostics**:
  - Added optional `:mutation` suffix filtering (matching replacement suffixes such as `:trunc`, `:floor`, `:ceil`, `:round`) so suppressing a likely-equivalent rounding mutation (e.g. `floor` → `trunc`) never hides distinguishable mutations at the same column (e.g. `floor` → `ceil`).
  - Added sanitized `did you mean` suggestions on mistyped `// tmt:ignore[...]` scopes and `available on line N: kind@COL, ...` selector hints on unused directives.
- **Static non-negative rounding hints and `likely_equivalent` annotations**:
  - Tracks lexical primitive-float and non-negative bindings (respecting `let mut`, same-name rebindings, block/`match`/closure shadowing, and rejecting signed-integer casts or custom `abs()` methods) to omit impossible negative examples from rounding hints and attach `likely_equivalent` + copy-pasteable `// tmt:ignore[input_gap@COL:trunc]` guidance on `floor` ↔ `trunc` gaps instead of auto-suppressing them.
- **Progress ETA**:
  - Appends an elapsed-time remaining estimate (`~Xs remaining`, `~XmYs remaining`, `~XhYm remaining`) to periodic stderr progress reports once at least one item completes.

## [0.20.2] - 2026-11-30

### Fixed

- **Prevent `proptest` regression seed accumulation in isolated working copies**:
  - When no existing `proptest-regressions/` or `*.proptest-regressions` files are present in the post-build workspace copy (and neither `PROPTEST_DISABLE_FAILURE_PERSISTENCE` nor a non-empty `TMT_KEEP_PROPTEST_PERSISTENCE` is set), `cargo-tmt` now sets `PROPTEST_DISABLE_FAILURE_PERSISTENCE=1` for test runs so failing mutant trials do not accumulate regression seeds, inflate subsequent replay times, or race under parallel `--jobs`.
  - Workspaces with committed or build-generated `proptest-regressions` files (including workspace-root `proptest-regressions/` for root-level `[lib] path = "lib.rs"` members) keep persistence enabled so existing regression cases continue to run; set `TMT_KEEP_PROPTEST_PERSISTENCE=1` to opt out when using a custom persistence path.

### Documentation

- Documented invoking `cargo-tmt` directly (rather than through shims or wrappers such as `asdf`, `mise`, or `cargo run`) when combining `timeout -s TERM` with redirected output so callers wait for partial reports to finish flushing, and documented the `proptest` failure-persistence policy in `README.md`.

## [0.20.1] - 2026-11-30

### Fixed

- **Witness phase `SIGINT` / `SIGTERM` interruption accounting and prompt shutdown**:
  - Interruption during witness test listing, candidate evaluation, or distinguishing-test verification now stops promptly without swallowing `Interrupted`, records unevaluated non-existing witness candidates (across the current and remaining files) in `mutants_not_evaluated`, preserves already-counted surviving witness findings in `findings` for count reconciliation, and skips finalizing the witness checkpoint phase so incremental checkpoint records remain resumable.
- **Audit phase interruption reporting**:
  - Interrupting `--audit` before or during the second trace recording pass now preserves partial audit results, sets `audit.trace_rerun_incomplete: true` (omitted when complete) so text output does not falsely claim identical trace reruns, and reconciles `audit.rebuilt` / `audit.not_compared` when source comparison is skipped or cut short by interruption.
- **Workspace interruption JSON and SARIF consistency**:
  - `--workspace --format json` now emits a top-level `"interrupted": true` flag on partial/early interruption (omitted on normal runs) and emits valid JSON/SARIF instead of 0-byte stdout when interrupted before any member finishes.
  - `--workspace --format sarif` now appends an unsuccessful interrupted run when a workspace run stops before any member or between completed members, rather than reporting only completed members as successful.

## [0.20.0] - 2026-11-30

### Added

- **Partial reports on `SIGINT` / `SIGTERM` interruption**:
  - When stopped early by `SIGINT` or `SIGTERM` (including under `timeout`), `cargo-tmt` now emits a partial report containing already-completed outcomes with `"interrupted": true` (omitted on normal runs for schema compatibility) and `mutants_not_evaluated` counting unevaluated mutants across probe, `--source-only`, `--rebuild`, `--workspace`, and `--format jsonl`/`sarif`/`text`, while preserving exit codes `130` (`SIGINT`) / `143` (`SIGTERM`).
  - Interruptions skip `--write-baseline` updates and leave `--checkpoint` phases incomplete so existing baselines are never overwritten by partial runs and checkpointed runs remain resumable.
- **Kind- and column-aware killed-mutation warnings for `// tmt:ignore`**:
  - Broad `// tmt:ignore` directives that suppress a finding while also covering killed mutations at other columns on the same line now warn on stderr with a suggestion to narrow via `// tmt:ignore[kind@COL]` (same-column killed mutations and non-matching kind selectors are excluded to avoid false positives).
  - Unused `// tmt:ignore` warnings on evaluated lines now report the number of covered killed mutations when present.
- **Complete structured JSON diagnostics for baseline trace/listing failures**:
  - Baseline trace read failures, malformed baseline traces, and baseline test-listing failures now also return `BaselineError::Failed` so `--format json` emits a structured `baseline_failed` report instead of 0-byte stdout.

### Fixed

- **Config-file non-applicable option resilience**:
  - Running `--list` when `tmt.toml` sets `format = "sarif"` now warns on stderr and falls back to `text` instead of failing immediately (explicit CLI `--list --format sarif` remains an error).
  - Passing CLI `--no-verify` when `tmt.toml` sets `source_only = true` now cleanly clears `source_only` (and `literal_operators`) during config overlay instead of failing validation.

### Documentation

- Documented partial report emission on `SIGINT`/`SIGTERM`, `--test-wrapper` external-state idempotency and container session-label caveats, `rustfmt`-resilient standalone `// tmt:ignore` placement, and broad-ignore killed-mutation warnings in `README.md`.

## [0.19.0] - 2026-11-29

### Added

- **Always-present `--wrapper-grace` timeout outcomes**:
  - Added `wrapper_grace_outcomes: {"exited": N, "expired": M}` to JSON reports (and baseline error reports) whenever `--test-wrapper` is configured, always emitting both counters even when `0` so callers can distinguish zero grace timeouts from older tool versions.
- **Completed baseline timings and concise log summaries on baseline failure/timeout**:
  - Records elapsed seconds for every baseline runner that finishes during the baseline stage (`completed_timings`, sorted slowest-first) and prints a concise summary on stderr alongside the timed-out or failing runner.
  - Summarizes baseline failure and timeout logs (`log_summary`) by extracting failing tests (`test ... FAILED`, `FAIL [`), panic headers/messages, and error lines with UTF-8-safe per-line truncation and total byte caps, while pointing to the full log file on disk.
- **Structured JSON output on baseline failure/timeout**:
  - Single-package `--format json` (`--json`) now emits a valid JSON `BaselineErrorReport` (`"evaluation": "baseline_failed"` with `baseline_timeout` or `baseline_failure`) alongside exit code `1` instead of 0-byte stdout.
  - `--format jsonl` and `--workspace --format json` error entries now also include `"evaluation": "baseline_failed"` and the structured `baseline_timeout` / `baseline_failure` payload while preserving existing `package` and `error` fields.

## [0.18.0] - 2026-11-29

### Added

- **Cooperative `SIGTERM` shutdown and worker reaping**:
  - Extended the Unix signal handler (`src/interrupt.rs`) to catch `SIGTERM` alongside `SIGINT`, waking active test runners, `cargo metadata`, and test listing subprocesses via the self-pipe, stopping and reaping owned process groups before exiting with code `143` (or `130` for `SIGINT`), and escalating immediately to `SIGKILL` on a second `SIGINT`/`SIGTERM`.
  - Prints the interrupting signal name on stderr and reminds users to re-run with the same `--checkpoint` and work dir when checkpointing is active (including per-package workspace configs).
  - Updated TLA+ model `formal/tla/InterruptReap.tla` (`FirstSignalRecorded`) and verified 908 distinct states with 0 errors.
- **Column-scoped `// tmt:ignore` selectors and directive diagnostics**:
  - Added 1-based column selectors (`// tmt:ignore[@COL]`, `// tmt:ignore[kind@COL]`, and comma-separated combinations) so a single finding on a line can be suppressed without hiding other findings on the same line (replaces `IgnoreScope::Kinds` with `IgnoreScope::Filters` in the library API while preserving `LineIgnore::matches_kind`).
  - Emits stderr warnings for empty `// tmt:ignore[]` lists, unknown/invalid scope tokens, and active `// tmt:ignore` directives on evaluated lines (in both probe and `--source-only` modes) that match no findings.
- **Target argument, config version, and baseline-timeout diagnostics**:
  - Rejects file paths passed as `[DIR]` / `--dir` with a single-line sanitized error instructing users to pass the package/workspace directory and `--lines <path-relative-to-package-or-workspace>`.
  - Detects non-package subdirectories (no `Cargo.toml`): workspace member subdirectories fail with `--package <innermost-member>` and `--lines` hints; single-package subdirectories emit a stderr note that the whole package is being analysed.
  - Config parse errors (`tmt.toml` top-level and `[package.<name>]`, including unknown keys) now include `cargo-tmt v<version>` to surface binary version mismatches immediately.
  - Baseline timeout errors now name `--baseline-timeout <SECONDS>` directly in the message.

### Changed

- **Logical operator (`&&` / `||`) mutation locations**:
  - `SiteKind::Logic` now reports the line and column of the `&&` / `||` operator token itself rather than the start of the left-hand expression, so multiline `a\n || b\n || c` chains report each operator on its own line and single-line chains have distinct columns for `// tmt:ignore[@COL]`.
- **Documentation**:
  - Documented `--baseline-timeout <SECONDS>`, `--checkpoint` resume behaviour after `SIGINT`/`SIGTERM` or unevaluated outcomes, `--wrapper-grace` Rust `SIGTERM`/`Drop` caveats, and `// tmt:ignore` placement/column rules in `README.md`.

## [0.17.0] - 2026-11-29

### Added

- **Strict `--lines` validation and workspace-relative path resolution**:
  - `--lines` now resolves both package-relative paths (including shared sibling modules inside the workspace such as `../shared.rs`) and workspace-relative paths pointing into the analysed package (`crates/pricing/src/lib.rs:6`), while rejecting path traversal or symlinks escaping the workspace root.
  - Non-existent files, selectors matching no file in any selected workspace package, and line ranges starting past EOF now fail before building with exit code 1, distinguishing typos from valid files/lines with zero mutation sites (`evaluation: "no_sites"`).
- **Package-scoped and workspace-compatible baselines**:
  - Baseline v3 entries now record `package`, normalized `workspace_file`, and `line`, and single-package baseline files record top-level `package` metadata.
  - Applying a single-package baseline to a different package now fails with exit code 1 instead of silently suppressing findings with matching package-relative paths.
  - `--workspace` and multi-`-p` runs now support shared `--baseline` / `--write-baseline` files as well as per-package `[package.<name>] baseline` entries in `tmt.toml`.
  - Text output now names the applied baseline path and package when findings are suppressed.
- **Scope-preserving partial `--write-baseline` merges**:
  - Updating an existing baseline during a partial (`--lines`, `--since`, `--exclude-file`, `--shard`) or zero-site run now preserves out-of-scope entries and their `reason` values (and serializes concurrent baseline writes with an OS-enforced file lock).
  - Refuses partial updates on legacy v1 fingerprint baselines without modifying the file.
- **Rebuild-only witness accounting in default analysis**:
  - Default (probe) analysis now counts rebuild-only witness candidates in `mutants_not_built`, marking `evaluation: "partial"` (or `"no_mutants_executed"`) and showing the `--rebuild` hint when such candidates are present.
- **Integration-test-only `--since` notice**:
  - When `--since` detects changes (modified, added, deleted, renamed, or untracked) in integration test files of the selected test packages, reports record `unassessed_test_changes` and text output notes that integration test weakening is not evaluated under `--since` along with the full-package rerun command.

## [0.16.0] - 2026-11-29

### Added

- **Structured v3 baselines with persistent human-written reasons**:
  - `--write-baseline` now writes baseline format v3 entries containing finding context (`id`, `kind`, `file`, `item`, `code`, `survivors`) alongside an editable `reason` field, atomically via a temporary file and rename.
  - Regenerating an existing baseline preserves non-empty `reason` values by finding ID while refusing to overwrite malformed, unreadable, non-regular, or oversized (> 16 MiB) files.
  - `--baseline` remains backwards-compatible with v2 string ID lists and v1 fingerprint arrays.
- **Kind-scoped inline suppressions (`// tmt:ignore[kind, ...]`)**:
  - Added optional bracketed finding-kind filters (`input_gap`, `assertion_gap`, `survivor`, plus hyphenated forms such as `input-gap`) so suppressing one finding kind on a line does not hide unrelated findings on the same line.
  - Empty or unknown filter lists safely match nothing rather than suppressing the whole line; unscoped `// tmt:ignore` and the public `baseline::ignored_lines` helper retain their previous semantics.
- **File exclusion globs (`--exclude-file` / `exclude_file`)**:
  - Added repeatable `--exclude-file <PATTERN>` CLI flag and `exclude_file` in `tmt.toml` (top-level and per-package `[package.<name>]`) supporting `*`, `?`, and `**` globs against package-relative paths, recorded in `report.analysis.exclude_files` and checkpoint identity.
  - Uses linear-memory matching with pattern validation (non-empty, <= 4096 bytes, no control/BiDi characters) and preserves runtime injection when `src/lib.rs` itself is excluded.
- **Documentation**:
  - Expanded the README Security note to warn that mutations can alter endpoint-selection branches and fall back to real external services if live credentials or reachable endpoints are present in the test environment.

## [0.15.0] - 2026-11-28

### Added

- **Independent baseline trace time budget (`--baseline-timeout` / `baseline_timeout`)**:
  - Added `--baseline-timeout <SECONDS>` and `tmt.toml` `baseline_timeout` (validated `>= 1`, default compatible 3600s, recorded in `report.analysis.baseline_timeout_seconds`) independent of `--timeout` for mutant trials.
  - On budget exceedance, atomically writes structured rerun/exclusion diagnostics to `<work-dir>/baseline-timeout.json` (capturing `stage`, `runner`, isolated `test`, `elapsed_seconds`, `budget_seconds`, `completed_baselines`/`total_baselines`, `partial_baseline: true`, `log`, `lines`, `rerun_args`, and `exclude_args`), reports matching details on stderr, and aborts with exit code 1 so a partial baseline is never treated or reported as a complete trace.

### Fixed

- **Cooperative SIGINT worker reaping and work-directory lock release**:
  - Installed an async-signal-safe Unix `SIGINT` handler with a non-blocking self-pipe wake channel integrated into `kqueue`/`pidfd` child exit waiters and Cargo build progress loops.
  - On the first `SIGINT`, stops scheduling new work, sends `SIGTERM` to owned active test/build process groups with a bounded 2-second grace period (escalating immediately to `SIGKILL` on a second `SIGINT` or after grace expiry), reaps all owned children and surviving group descendants before exiting with status `130`, and releases the work-directory lock so follow-on invocations acquire it cleanly while preserving mutual exclusion while any worker is alive.
  - Added TLA+ model `formal/tla/InterruptReap.tla` and macOS/Unix real-process integration tests covering `SIGTERM`-obeying and `SIGTERM`-ignoring mutant workers.

## [0.14.0] - 2026-11-27

### Added

- **Single-build targeted probes for range membership, slice `get`/`get_mut` ranges, `clamp` cast bounds, and `position`/`rposition`** (further reducing library source-rebuild candidates on `targeted-mutation` itself from 131 to 103, 98.1% overall probe coverage):
  - **Range membership endpoint probes (`(a..b).contains(x)` ↔ `(a..=b).contains(x)`)**: autoref-specialized for primitive ordered types (all 12 integer types, `f32`/`f64`, and `char`), reborrowing arguments (`&*(x)`) to avoid moving `&mut` bindings, emitting a provable `INPUT GAP` when no test passes an input equal to the upper endpoint `b` (with `a <= b`), and running only upper-endpoint-matching tests otherwise.
  - **Slice/string `.get(a..b)` / `.get_mut(a..b)` range probes**: extends `RangeIndex` (`Get` / `GetMut` modes) to switch between `Range` and `RangeInclusive` directly on simple single-line receivers with pure bounds.
  - **`clamp` cast bounds and 128-bit integer support**: allows side-effect-free `as` cast sources (literals, paths, and nested casts without `Deref`) in `is_infallible_bound` and adds `i128`/`u128` implementations to `ClampPrim`.
  - **Iterator `position` ↔ `rposition` probes**: autoref-specialized to `DoubleEndedIterator + ExactSizeIterator` (falling back to `opaque` without compile errors on non-double-ended or non-exact-size iterators such as `str::chars()`), preserving original evaluation and iterator state during tracing and running reaching tests only.

## [0.13.0] - 2026-11-27

### Added

- **Single-build targeted probes for indexed ranges, literal sets, and short-circuiting match guards** (reducing source-rebuild candidates on `targeted-mutation` itself from 305 to 217):
  - **Indexed range endpoint probes (`&xs[a..b]` ↔ `&xs[a..=b]`, `&mut xs[a..b]` ↔ `&mut xs[a..=b]`, `xs[a..b].read_method()`)**: switches between real `Range` and `RangeInclusive` at the indexing expression on simple single-line places with pure bounds, preserving identical return types, borrow modes (without requiring `IndexMut<RangeFull>`), evaluation order, out-of-bounds panics, and `usize::MAX` endpoints without `RANGE_AT_TOP` skips.
  - **Targeted literal-set element deletion (`[lit1, lit2, ...].contains(&x)`)**: lowers 2–8 distinct primitive literal sets with explicit shared-reference arguments into autoref-specialized probes (`LitSetPrim` / `AnyLitSet`) that record per-element match masks (`S` trace records), report unmatched elements directly as provable `INPUT GAP` findings without running tests, run matched elements only against matching tests, fall back to `opaque` if a trait overrides slice semantics, and unify `b'...'` byte literals with integer literals during duplicate detection.
  - **Short-circuiting `match` guard probes**: evaluates `guard_override` before the guard expression so constant `true`/`false` replacements skip guard evaluation and match source mutations even when a guard has side effects or early exits (`return`/`?`), while preserving `INPUT GAP` planning for strictly pure guards (trivial literals/paths or runtime-verified primitive comparisons).

## [0.12.0] - 2026-11-27

### Added

- **Eight new single-build targeted mutation rules** (with autoref specialization so custom types with matching method names remain opaque without false positives, plus matching `--rebuild` / `--source-only` edits):
  - **Saturating and wrapping arithmetic (`SaturatingArith`)**: `a.saturating_{add,sub,mul}(b)` ↔ `a.wrapping_{add,sub,mul}(b)` on all 12 primitive integer types, emitting a provable `INPUT GAP` when no test triggers differing results under overflow/underflow.
  - **String whitespace trimming (`StrTrim`)**: `s.trim()` → `s.trim_start()` / `s.trim_end()` and `s.trim_start()` / `s.trim_end()` → `s.trim()`, preserving receiver borrow lifetimes across `&str`, `String`, and `&String` and checking both slice length and pointer position (`core::ptr::eq`) for all-whitespace inputs.
  - **ASCII case-insensitive equality (`StrCaseEq`)**: `a.eq_ignore_ascii_case(b)` → strict equality across `str`, `String`, `[u8]`, `Vec<u8>`, `[u8; N]`, and `u8` (using `.eq(...)` in source rebuilds to preserve auto-deref/auto-ref resolution), emitting a provable `INPUT GAP` when no test matches only by ignoring ASCII case.
  - **Absolute value (`Abs`)**: `x.abs()` → `x` on signed integers and floats, checking `to_bits()` on floats (distinguishing `-0.0` and `-NaN`) and `cfg!(debug_assertions)` on signed `T::MIN`, emitting a provable `INPUT GAP` when no test passes a negative value.
  - **Iterator limits (`IterLimit`)**: `iter.take(n)` → `iter.take(usize::MAX)` and `iter.skip(n)` → `iter.skip(0)` specialized to `Iterator` with `usize` counts (leaving `std::io::Read::take(u64)` and custom methods untouched, and preserving count-expression side effects in source rebuilds).
  - **Endian byte-order swaps (`EndianSwap`)**: `x.to_be_bytes()` ↔ `x.to_le_bytes()` and `x.to_be()` ↔ `x.to_le()` on multi-byte primitive integers (excluding 1-byte `u8`/`i8`), emitting a provable `INPUT GAP` when every observed value is byte-palindromic (`x == x.swap_bytes()`).
  - **Bit-count swaps (`BitCount`)**: `x.leading_zeros()` ↔ `x.trailing_zeros()` and `x.leading_ones()` ↔ `x.trailing_ones()` across all 12 primitive integer types, emitting a provable `INPUT GAP` when leading and trailing counts agree on every test.
  - **Loop control swaps (`LoopCtrl`)**: unlabeled, value-less `break` ↔ `continue` inside loops (restricting `continue` → `break` to unit-typed `for`/`while` loops so value-bearing or diverging `loop` expressions always type-check), run only against reaching tests.

## [0.11.1] - 2026-11-27

### Improved

- **Event-driven child process exit waiting (`kqueue` / `pidfd`)**:
  - Replaced polling sleeps when waiting on test binaries with kernel exit notifications (`kqueue` `EVFILT_PROC`/`NOTE_EXIT` on macOS and `pidfd_open` + `poll` on Linux `x86_64` 64-bit, `aarch64`, `x86`, and `riscv64`, falling back to bounded sleep polling elsewhere), eliminating per-mutant wait latency while preserving timeout and interrupt handling.
- **Copy-on-Write executable cloning for witness runs (`fclonefileat` / `FICLONE`)**:
  - Used APFS `fclonefileat(2)` on macOS (falling back to regular copy when BSD file flags such as `UF_IMMUTABLE` are set) and `ioctl(FICLONE)` on Linux (`x86_64` 64-bit, `aarch64`, `x86`, `riscv64`) when staging witness test binaries, with a file-length mismatch short-circuit in `WorkCopy` byte comparisons.
- **SIMD-accelerated line and trace scanning (NEON / SSE2)**:
  - Accelerated newline and tab scanning in `LineIndex::new` and `Trace::parse` using `aarch64` NEON and `x86_64` SSE2 intrinsics, paired with borrow-first `BTreeMap` lookups and fast ASCII `u32` parsing while preserving exact `str::lines` and `str::parse` compatibility.
  - Pre-indexed primitive arithmetic and cast-probe spans per file during planning to avoid repeated AST scans.
- **Lean 4-verified planner and runtime probe optimizations**:
  - Proved 4-bit comparison truth-table masks, `BitVec` disjoint-bit identities, domain-universal comparison equivalence, and zero-allocation `str::replace` vs `replacen(..., 1)` equivalence in `formal/lean/Planner.lean` (Lean 4 v4.36.0, zero warnings).
  - Applied the verified bitmask table in `src/plan.rs` and `src/runtime/tmt_rt.rs`, added zero-allocation `str_replace_differs`, deferred `Val::tmt_val()` conversion behind `idle(site)` on comparison probes, added `bits_known` / `StrAffix` short-circuits, and batched per-thread trace backlog flushes.

## [0.11.0] - 2026-11-26

### Added

- **Project and workspace configuration file (`tmt.toml`)**:
  - Added auto-discovery walking upward from the target directory to the workspace root (`[workspace]` in `Cargo.toml`) or `.git` boundary for `tmt.toml`, `.config/tmt.toml`, or `.cargo/tmt.toml` (failing explicitly if more than one candidate exists in the same directory), plus `--config <FILE>` and `--no-config` CLI flags.
  - Supported declarative persistence of project-level mutation, test-selection, Cargo build, output, and fixture/work-directory options with `[package.<name>]` per-package overrides applied consistently across single-package runs (including single-member virtual workspaces with glob `members`) and `--workspace` / multi-`-p` runs (including per-package `work_dir`, copy/fixture differences, and per-package `source_only = true` sharding).
  - Enforced `built-in defaults < top-level config < [package.<name>] < CLI flags` precedence with automatic cross-layer conflict resolution (e.g. CLI `--source-only` overriding `rebuild = true`, or `--features` overriding `all_features = true`) and empty-array clearing (`[]`).
  - Hardened config loading with `#[serde(deny_unknown_fields)]`, 1 MiB read cap on opened regular files (`O_NONBLOCK` / `O_NOFOLLOW` on Unix to prevent FIFO hangs and symlink escapes outside the auto-discovered directory), NUL/control/BiDi character rejection across both raw text and TOML-decoded strings/paths/keys, and project-root-relative resolution for `baseline` and `work_dir`.

## [0.10.3] - 2026-11-25

### Improved

- **Runtime cast-source type observation for disjoint `|` ↔ `^`**:
  - Added lightweight `CastPrim` / `CastAny` runtime observation probes (`C <site> <slot> <min|-> <max|->`) for non-literal primitive casts (`as u32`, etc.) and primitive `From::from` operands inside `|` / `^`, allowing `rustc`'s own type inference to prove disjoint widening bit-packing even across inferred iterators and method chains such as `bytes.chunks(3)` and `chunk.get(1).copied().unwrap_or(0)`.
  - Stayed conservative on polymorphic/conflicting observations across calls or binaries, generic fallbacks, signed widening, pointer casts/aliases (preserving `&mut T` reborrows), and shadowed `From` traits (including `#![no_implicit_prelude]`).
- **Progress and empty-run diagnostic polish**:
  - Counted only files containing at least one active site in `tmt: N sites in M file(s)` (using singular `file` for 1).
  - Omitted the `--source-only` suggestion on `NoMutantsExecuted` when every candidate was skipped solely as unviable/uncompilable (`unreached` empty, `mutants_not_built == 0`, `mutants_not_evaluated == 0`).
  - Appended `(<N>s elapsed)` when repeated periodic build-progress ticks emit the same status line while waiting on crate compilation/linking.

## [0.10.2] - 2026-11-25

### Improved

- **Widening-cast bit-packing disjointness for `|` ↔ `^`**:
  - Extended static `possible_ones` bit-disjointness analysis to track lexical primitive integer/slice bindings and handle widening casts (`as u32`, nested casts, slice/array indexing, and primitive `u32::from(...)`), skipping equivalent `|` ↔ `^` (`ArithSwap2`) mutants in common binary-encoder patterns such as `((first as u32) << 16) | ((second as u32) << 8) | third as u32`.
  - Remained conservative on signed widening sign-extension, overloaded binary operators, shadowed bindings (`let`, `if let`/`while let` chains, inline `mod` namespaces, `#[cfg]` bindings), and shadowed primitive type names, and fixed parenthesis stripping in the driver's primitive-operand matcher so sibling parenthesized expressions like `(a << 16) | (b << 8)` are not mis-stripped.
- **Byte and character literal formatting in `nearest values` and comparison gaps**:
  - Recognized `b'...'` byte literals and `'...'` character literals as comparison `LiteralSide` values, instrumented `char` comparisons using an order-preserving bijection onto the contiguous scalar range `0..=0x10_D7FF` (eliminating the `0xD800..=0xDFFF` surrogate gap), and rendered observed values and suggested inputs with readable literal + numeric representations (e.g. `` `tag` = b'o' (111) ``, `` `ch` = 'o' (111) ``).
- **Work-directory lock contention diagnostics**:
  - Atomically recorded the lock holder's PID in `<work-dir>/.tmt-lock/pid` (best-effort) and read it safely without following symlinks or blocking on special files (`O_NOFOLLOW | O_NONBLOCK` on Unix, `FILE_FLAG_OPEN_REPARSE_POINT` on Windows), appending `(last recorded pid <PID>)` when available and hinting to pass a separate `--work-dir` for parallel runs.

## [0.10.1] - 2026-11-25

### Fixed

- **Effect-trace representative selection with `UNKNOWN_TEST` (`"?"`)**:
  - Picked the first named test as representative when `UNKNOWN_TEST` (`"?"`) is mixed with named tests in an effect-trace test list instead of rendering `` `?` (and N more) ``, and rendered unnamed-only lists as `"a test"` / `"a test (and N more)"`.
- **Static bit-disjointness filtering and clearer advice for `|` ↔ `^`**:
  - Recorded primitive integer type bounds on `|` and `^` probes and skipped the equivalent `|` ↔ `^` (`ArithSwap2`) mutation when runtime-verified primitive sub-expressions prove `(lhs_possible_ones & rhs_possible_ones) == 0` (covering constant shifts, bitmasks, unsigned remainders, and power-of-two mul/div, while conservatively preserving signed right shifts, overloaded operators, and any site where `differs2` was observed).
  - Updated `INPUT GAP` advice for `|` ↔ `^` when disjointness cannot be statically proved to explain that operands must share at least one set bit and that `|` and `^` are equivalent if disjoint by construction.
- **Standard collection capacity-hint noise filtering**:
  - Skipped pure capacity-hint expressions in standard collection constructors (`Vec`, `String`, `VecDeque`, `BinaryHeap`, `HashMap`, `HashSet`, `OsString`, `PathBuf`, `CString`, `BytesMut`, `SmallVec`, `IndexMap`, `IndexSet` `with_capacity` / `with_capacity_and_hasher` / `reserve` / `reserve_exact`) and `.reserve_exact(...)`, as well as statement deletion on plain-place `reserve` / `reserve_exact` calls, while keeping non-capacity arguments, side-effecting blocks/receivers, custom domain APIs, and fallible `try_reserve` intact.
- **Duplicate enclosing `ASSERTION GAP` on constant-operand `||` / `&&`**:
  - Suppressed surviving `||` ↔ `&&` (`LogicSwap`) assertion gaps when every observed evaluation produced a boolean value where `a || b == a && b` (all `(false, false)` for `||` or all `(true, true)` for `&&`) and the right-hand operand is syntactically side-effect-free, accounting for the survivor under `survivor_breakdown.redundant_constant` so report counts continue to reconcile.

## [0.10.0] - 2026-11-25

### Added

- **External parent-relative path staging (`--stage-external <SRC[=REL]>`)**:
  - Added repeatable `--stage-external` supporting both shorthand (`../../proto`) and explicit (`SRC=REL`) forms to stage parent-relative files and directories into a confined subdirectory layout under `<work-dir>/src` for monorepo subpackages whose `build.rs` or `include_str!` references shared parent paths.
  - Enforced symlink confinement to the staged root, case-insensitive collision rejection, and `WorkCopy` separation between staged external paths and the workspace copy.
- **Substring/module test filtering and Cargo-compatible target flags**:
  - Added repeatable `--test-filter <PATTERN>` for substring and module-prefix libtest filtering (combined with `--include-test` via union and `--exclude-test` via exclusion).
  - Added `--lib`, `--bins`, and repeatable `--test <NAME>` target selection flags (including explicit selection of `test = false` targets).
  - Added pre-build target validation against `cargo metadata` and actionable zero-test hints (suggesting `--lib` / underscore library target names when a binary target has no tests, and suggesting `--test-filter` when `--include-test` matches a runnable test only by substring).
- **Streaming Cargo build progress and persistent repair exclusion cache**:
  - Streamed `cargo test --no-run --message-format=json` output to report compiled/cached crate counts and the latest crate name to stderr every 5 seconds during long builds (suppressed under `--quiet`).
  - Cached compile-error repair exclusions in `<work-dir>/.tmt-repair-cache.json` using exclusive atomic writes (`create_new` + `rename`) and a SHA-256 fingerprint covering the full staged tree, external path dependencies, environment variables, Cargo configuration, and `rustc` version so identical repeat runs finish in a single build.

### Fixed

- **Skip pointless repair rebuilds on non-probe compile errors**:
  - Detected missing-file and compile-time environment errors (`include_str!`/`include_bytes!`/`include!`, undefined `env!`, and `E0583` missing modules) outside probe-inserted text and exited immediately without running an unnecessary repair rebuild.

## [0.9.0] - 2026-11-25

### Added

- **Reconcilable report mutant counts (`mutants_survived`, `survivor_breakdown`, `Report::counts_reconcile`)**:
  - Added top-level `mutants_survived` (`mutants_run - mutants_killed`) and `survivor_breakdown` (`reported`, `suppressed`, `redundant_constant`, `preexisting_unchanged`, `unchanged_not_compared`, `unconfirmed_gap`) to JSON reports so that every run satisfies `mutants_run == mutants_killed + mutants_survived`, `mutants_timed_out <= mutants_killed`, and `mutants_survived == sum(survivor_breakdown)`.
  - Added text-output breakdown lines for surviving mutants intentionally not emitted as findings.
  - Documented exact report count definitions, subset relationships, and evaluation statuses in `README.md` and `cargo tmt --help`.
- **Explicit partial evaluation status (`Evaluation::Partial`)**:
  - Added `evaluation: "partial"` in JSON/SARIF reports and `(partial evaluation: some mutants were not built or evaluated)` in text output whenever `mutants_run > 0` and any mutants remain unbuilt (`mutants_not_built > 0` without `--rebuild`), unevaluated (`mutants_not_evaluated > 0`), skipped (`skipped_sites > 0` or `UnparseableSource`), uncompared against earlier tests (`survivor_breakdown.unchanged_not_compared > 0`), unconfirmed timeouts, or `--source-only` timeouts.

### Changed

- **Public Rust API & JSON/SARIF `evaluation` compatibility**:
  - `report::Evaluation` now includes `Evaluation::Partial` (`"partial"` in JSON/SARIF), and `report::Report` includes `mutants_survived` and `survivor_breakdown`. Exhaustive `match` arms on `Evaluation`, struct literals constructing `Report` without `..Report::default()`, and JSON/SARIF consumers validating a closed set of `evaluation` strings should be updated for `"partial"`.

### Fixed

- **`--since` earlier-test comparison & unbuilt revert accounting**:
  - Distinguished confirmed preexisting survivors in unchanged code (`preexisting_unchanged`) from survivors whose earlier-test comparison could not be established (`unchanged_not_compared`, e.g. when earlier tests fail to build/pass or cannot all be restored) and marked the latter as `evaluation: "partial"`.
  - Counted unbuilt `--since` revert mutants across all changed files (including const-only files without probe sites) in both early-return and normal paths so they are not hidden as `no_sites` or omitted from `mutants_not_built`.
- **Witness evaluation accounting**:
  - Classified `Outcome::Unable` and non-compiler build failures during witness trials under `mutants_not_evaluated` instead of `mutants_killed` or `unviable_mutants`, and avoided checkpointing `Outcome::Unable` witness trials so resumed runs retry them.

## [0.8.0] - 2026-11-25

### Added

- **Six value-aware targeted mutation rules**:
  - `s.starts_with(p)` / `s.ends_with(p)` → `s.contains(p)` (provable `INPUT GAP` when no test passes a string containing `p` away from the start/end).
  - `s.replace(a, b)` ↔ `s.replacen(a, b, 1)` (provable `INPUT GAP` when `a` never occurs more than once).
  - `x.clamp(lo, hi)` → `x.min(hi)` (drop lower bound) and `x.max(lo)` (drop upper bound), with infallible-bound probe specialization, reversed/NaN panic tracking, and source-built fallback for potentially panicking or side-effecting bounds.
  - `x.floor()` / `.ceil()` / `.round()` / `.trunc()` → two rounding-mode alternatives each (provable `INPUT GAP` with concrete distinguishing examples when observed inputs do not separate rounding modes).
  - `iter.all(closure)` ↔ `iter.any(closure)` on `Iterator` receivers (using method auto-reborrow and `Iterator` autoref specialization so `&mut` iterators, `Copy` iterators, and non-`Iterator` custom types compile without skips).
  - `[lit1, lit2, ...].contains(&x)` element pruning (source-built under `--rebuild` / `--source-only`), with canonical value deduplication (including `f32`/`f64`, hex/decimal, signed zero, and raw strings) and per-element survivor descriptions.
- **AST sub-hunk undo for `--since`**:
  - Decomposes multi-addition diff hunks into independent AST sub-hunk reverts for added `&&`/`||` terms, added struct literal fields (with `..base`), and added standalone statements, catching an untested clause inside an otherwise-tested hunk while preserving whole-hunk `all_undone` semantics, `#[cfg(test)]`/`#[mutants::skip]` guards, and `line!()`/`column!()`/`#[track_caller]` location sensitivity.
- **Stronger-assertion struct field narrowing**:
  - When a surviving mutant and the original return the same multi-field `Debug` struct differing on exactly one field (recursively, supporting nested structs, raw keywords like `r#type`/`r#gen`, and Unicode identifiers), compiler-verifies `&result.<path> == &(<value>)` and suggests `assert_eq!(call.<path>, <value>);` with `witness.field` populated in JSON (even when the struct does not implement `PartialEq`).
- **JSON `schema_version: 1`**:
  - Added top-level `schema_version: 1` (`report::SCHEMA_VERSION`) to single-package JSON reports, `--list --format json`, `--workspace --format json`, and every `--format jsonl` record (both success and error).
- **Terminal control-character sanitization**:
  - Sanitized untrusted project strings (paths, package names, source snippets, test names, witness output, CLI errors, and progress notes) across terminal stdout and stderr — stripping 7-bit/8-bit ANSI CSI/OSC/DCS/SOS/PM/APC/nF escape sequences, C0/C1/DEL control characters, Unicode BiDi override/isolate controls, and forged inline newlines — while keeping JSON, JSONL, and SARIF outputs lossless.

## [0.7.0] - 2026-11-24

### Added

- **Unified output format flag (`--format text|json|jsonl|sarif`)** while preserving `--json`, `--jsonl`, and `--sarif` as backward-compatible shorthand flags.
- **Grouped CLI help** organizing all options into six workflow sections (`Target & Scope`, `Mutation Mode`, `Test Execution & Selection`, `Output & Baselines`, `Performance & Cargo Build`, `Work Directory & Fixtures`) with compact `-h` summaries, detailed `--help` descriptions, usage examples, and an exit-code reference.
- **Expanded SARIF 2.1.0 reporting**:
  - Added rules for `unstable-prediction`, `weakened-test`, and `audit-disagreement`, plus `properties.audit` metadata on SARIF runs.
- **Structured audit diagnostics**:
  - Added `Audit.not_audited` for sampled survivors whose full re-run was `Unable` or an unconfirmed timeout.
  - Added `TraceDifference.rerun_failed` so trace rerun failures are distinguished from ordinary trace drift in text, JSON, and SARIF output.
- **Subreaper-aware orphan cleanup** (`ACTIVE_CHILDREN` tracking, PID 1 / Linux `PR_GET_CHILD_SUBREAPER` detection, Linux `pidfd_open` + `pidfd_send_signal` + `waitid(P_PIDFD)` with safe fallbacks, and non-Linux `ps`-bracketed `lsof` verification) with an updated `formal/tla/Leftovers.tla` model.
- **Documentation**:
  - Documented `i128`/`u128` probe specialization limits (`--source-only` workaround) and async/thread-pool worker thread attribution limits (`tokio`/`rayon`, `--isolate-tests` workaround) in `README.md`.

### Changed

- **Consistent CLI exit codes**:
  - All CLI argument parse, range, and conflict errors now exit with code `1` (instead of clap's default `2`), keeping exit code `2` unambiguous for test gaps, unstable predictions, and audit discrepancies in CI pipelines.
  - `--audit` discrepancies (`disagreements`, `source_disagreements`, and `trace_differences`) now count as gaps and return exit code `2` (while unconfirmed timeouts still take precedence with exit code `3`).
- **Baseline ignore-comment lexing**:
  - Replaced line-based comment scanning with a Rust lexer supporting string literals, raw strings, escaped character literals (`'\''`), and nested block comments (`/* ... */`). Inline trailing `// tmt:ignore` comments now apply only to their own line, while standalone comment lines continue to apply to the next line.
- **Stronger-assertion witness discovery**:
  - Added support for `super::f(...)` calls inside direct child `mod tests` modules, normalized argument token deduplication so duplicate/reformatted calls do not crowd out distinct inputs within the 4-call budget, and bounded scenario memory to `O(MAX_CALLS)`.
  - Included boundary source mutants in stronger-assertion witness synthesis and preserved original binaries with exclusive `create_new` temporary files during shared witness runs.
- **Parallel filtered timing pre-warming**:
  - Keyed cached filtered baseline timings by `(test_threads, filter)` and pre-warmed uncached jobs serially at the parallel thread count. Added a warning when combining `--source-only` with `--jobs > 1`.
- **Internal module structure**:
  - Extracted shared witness AST helpers into `src/witness/common.rs`, split `src/instrument.rs` and `src/driver.rs` into cohesive submodules, and decomposed `run_package` into focused phase helpers without changing public APIs.

### Fixed

- **Probe runtime memory ordering**: used `Release`/`Acquire` ordering on `MODE` so `TARGET` writes are guaranteed visible on weakly ordered architectures (e.g. ARM64), added fast `idle(site)` short-circuits, and fixed `-0.0`/`+0.0`/NaN handling in `MinMaxPrim`.
- **Checkpoint partial completion**: kept checkpoints resumable when `Outcome::Unable` remains in the `source` phase instead of marking the campaign completed (verified with `formal/tla/CampaignCheckpoint.tla`).
- **Work-copy and wrapper safety**: skipped special files (FIFOs, sockets, device nodes) and symlinks pointing into excluded paths during workspace copying; rejected absolute, parent-traversal, and control-character paths in `--test-wrapper`; rejected `--jobs 0`.
- **Output fixtures on case-insensitive filesystems**: safely allowed case-only renames of owned fixtures while rejecting hard links to unowned files (`same_directory_entry`).
- **Git diff & scope parsing**: unified `Scope::from_diff` with `hunks()` to avoid mistaking `+++ ` lines in diff bodies for file headers and handled `diff.suppressBlankEmpty=true`.
- **Instrumentation edge cases**: preserved inner attributes (`#![...]`) at the start of function bodies, avoided dropping meaningful trailing commas in 1-element tuples during `same_built_tokens`, inserted whitespace when removing unary `!`/`-` would merge tokens, and skipped `#[cfg]`/`#[cfg_attr]`/`#[mutants::skip]`-annotated assignments (including destructuring assignments).
- **Process cleanup and audit accuracy**: killed timed-out/errored child processes before leftover sweeps, guarded process-group signalling with `id > 1`, snapshotted nextest child groups before `wait`, skipped Linux pseudo-FDs (`/proc/<pid>/fd/*`) without dropping renamed regular files, and avoided reporting `Unable`/unconfirmed-timeout audit reruns as false disagreements.
- **SARIF path handling**: normalized Windows separators without breaking Unix literal backslashes or existing Windows baseline paths.
- **Campaign identity**: hashed canonicalized executable targets when the invoked binary is a symlink.

## [0.6.0] - 2026-11-24

- Added `first()` / `last()` sequence-end mutations when tests never observe sequences with more than one element.
- Added stronger-assertion witness synthesis under `--rebuild`, replaying existing unpinned calls from tests in place to suggest concrete `assert_eq!` values along with the test name, line, and column.
- Preserved original line endings across probes and source mutants and added property tests over generated Rust programs.

## [0.5.3] - 2026-11-23

- Refined token-level `cfg`-excluded diff comparisons for `--since` change-undone analysis (`line!`/`column!`/`#[track_caller]`, trailing commas, `RUSTFLAGS`, and macro prose vs. `#[doc = "..."]`).

## [0.5.2] - 2026-11-23

- Kept test code intact when undoing multiple hunks together, skipped changes entirely outside the active build's `cfg` features, and refined shift/equality reachability bounds.

## [0.5.1] - 2026-11-23

- Preserved test code when undoing single changes, restricted product reachability to primitive integer operations, and tried change-undone mutants even where no probe site exists.

## [0.5.0] - 2026-11-23

- Added `--since` change-undone analysis (`UNTESTED CHANGE`) and weakened-test detection (`weakened` findings when test edits allow previously caught mutants to survive).
- Added reachability filtering (with Lean 4 proofs) so impossible integer boundary values (multiples of powers of two, bitmasks, remainders) are not requested.
- Added rounding-order (`a * b / c` -> `a / c * b`) and multi-argument composite key omission witnesses under `--rebuild`.

## [0.4.1] - 2026-11-23

- Added Rust 2015 and 2018 edition support in the injected runtime, fixed Git quoted diff paths with spaces under `--since`, and improved unevaluated mutant reporting for `cfg`-disabled code.

## [0.4.0] - 2026-11-23

- Added leftover-process sweeping via inherited locked file descriptors (`TMT_LEAVE_PROCESSES` opt-out) with a TLA+ model (`formal/tla/Leftovers.tla`).
- Tightened unstable prediction classification and output fixture symlink/replacement safety.

## [0.3.1] - 2026-11-22

- Disabled probe recording in forked children before `exec` (`pre_exec` safety) so child processes cannot deadlock on inherited runtime locks.

## [0.3.0] - 2026-11-22

- Added resumable campaigns (`--checkpoint`), declared isolated Cargo output fixtures (`--copy-output-fixture`), Git index snapshots (`--git-index`), workspace runs (`--workspace`, `--test-workspace`, `--jsonl`, workspace SARIF), sharding (`--shard`, `--sharding`), `--list`, `--error`, `--source-only`, `--test-tool nextest`, and major performance optimizations across tracing, effects replay, and SARIF streaming.

## [0.2.1] - 2026-11-21

- Limited Cargo builds to selected `--test-target` artifacts when Cargo can express the selection exactly.

## [0.2.0] - 2026-11-20

- Initial public release of targeted mutation testing (`cargo tmt`) with runtime probes, interval-based input-gap planning, assertion-gap effect tracing, `--rebuild` witnesses, baselines, SARIF output, and formal Lean/PICT/TLA+ verification artifacts.

[0.27.1]: https://github.com/t-k/targeted-mutation/compare/v0.27.0...v0.27.1
[0.27.0]: https://github.com/t-k/targeted-mutation/compare/v0.26.0...v0.27.0
[0.26.0]: https://github.com/t-k/targeted-mutation/compare/v0.25.2...v0.26.0
[0.25.2]: https://github.com/t-k/targeted-mutation/compare/v0.25.1...v0.25.2
[0.25.1]: https://github.com/t-k/targeted-mutation/compare/v0.25.0...v0.25.1
[0.25.0]: https://github.com/t-k/targeted-mutation/compare/v0.24.0...v0.25.0
[0.24.0]: https://github.com/t-k/targeted-mutation/compare/v0.23.0...v0.24.0
[0.23.0]: https://github.com/t-k/targeted-mutation/compare/v0.22.1...v0.23.0
[0.22.1]: https://github.com/t-k/targeted-mutation/compare/v0.22.0...v0.22.1
[0.22.0]: https://github.com/t-k/targeted-mutation/compare/v0.21.0...v0.22.0
[0.21.0]: https://github.com/t-k/targeted-mutation/compare/v0.20.2...v0.21.0
[0.20.2]: https://github.com/t-k/targeted-mutation/compare/v0.20.1...v0.20.2
[0.20.1]: https://github.com/t-k/targeted-mutation/compare/v0.20.0...v0.20.1
[0.20.0]: https://github.com/t-k/targeted-mutation/compare/v0.19.0...v0.20.0
[0.19.0]: https://github.com/t-k/targeted-mutation/compare/v0.18.0...v0.19.0
[0.18.0]: https://github.com/t-k/targeted-mutation/compare/v0.17.0...v0.18.0
[0.17.0]: https://github.com/t-k/targeted-mutation/compare/v0.16.0...v0.17.0
[0.16.0]: https://github.com/t-k/targeted-mutation/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/t-k/targeted-mutation/compare/v0.14.0...v0.15.0
[0.14.0]: https://github.com/t-k/targeted-mutation/compare/v0.13.0...v0.14.0
[0.13.0]: https://github.com/t-k/targeted-mutation/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/t-k/targeted-mutation/compare/v0.11.1...v0.12.0
[0.11.1]: https://github.com/t-k/targeted-mutation/compare/v0.11.0...v0.11.1
[0.11.0]: https://github.com/t-k/targeted-mutation/compare/v0.10.3...v0.11.0
[0.10.3]: https://github.com/t-k/targeted-mutation/compare/v0.10.2...v0.10.3
[0.10.2]: https://github.com/t-k/targeted-mutation/compare/v0.10.1...v0.10.2
[0.10.1]: https://github.com/t-k/targeted-mutation/compare/v0.10.0...v0.10.1
[0.10.0]: https://github.com/t-k/targeted-mutation/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/t-k/targeted-mutation/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/t-k/targeted-mutation/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/t-k/targeted-mutation/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/t-k/targeted-mutation/compare/v0.5.3...v0.6.0
[0.5.3]: https://github.com/t-k/targeted-mutation/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/t-k/targeted-mutation/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/t-k/targeted-mutation/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/t-k/targeted-mutation/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/t-k/targeted-mutation/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/t-k/targeted-mutation/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/t-k/targeted-mutation/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/t-k/targeted-mutation/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/t-k/targeted-mutation/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/t-k/targeted-mutation/releases/tag/v0.2.0
