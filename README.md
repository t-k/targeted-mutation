# targeted-mutation

[![Crates.io](https://img.shields.io/crates/v/targeted-mutation.svg)](https://crates.io/crates/targeted-mutation)
[![CI](https://github.com/t-k/targeted-mutation/actions/workflows/ci.yml/badge.svg)](https://github.com/t-k/targeted-mutation/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![MSRV: 1.88](https://img.shields.io/badge/rustc-1.88%2B-orange.svg)](#quick-start)

**Targeted mutation testing for Rust (`cargo tmt`)**: finds the realistic wrong implementations your tests would let through — and tells you the **exact input or assertion** that catches them.

> Other languages: [JavaScript and TypeScript](https://github.com/t-k/targeted-mutation-ts) · [Go](https://github.com/t-k/targeted-mutation-go) · [Kotlin](https://github.com/t-k/targeted-mutation-kotlin) · [F\* and Pulse](https://github.com/t-k/targeted-mutation-fstar) · [Python](https://github.com/t-k/targeted-mutation-python) · [Swift](https://github.com/t-k/targeted-mutation-swift) · [C](https://github.com/t-k/targeted-mutation-c)

## Why targeted mutation testing?

Classic mutation testing mutates code blindly (`<` → `<=`), recompiles the crate for every mutant, runs the whole test suite each time, and leaves you with *"mutant survived"* to diagnose by hand.

**`cargo tmt` flips the workflow:**

1. It compiles your crate **once** with runtime-switched probes and traces what values your tests actually feed each site.
2. From those observations, it uses **interval arithmetic** to compute the boundary mutants guaranteed to pass every test (for deterministic tests; re-verified by default) — without needing AI or an SMT solver.
3. For mutants that *do* change an observation, it runs **only the tests affected by that site**, traces what changed downstream, and points straight to the missing input or weak assertion.

![Classic Mutation Testing vs. Targeted Mutation Testing](docs/images/classic-vs-targeted.svg)

| | Classic mutation testing | Targeted mutation testing (`cargo tmt`) |
|---|---|---|
| **Builds** | Rebuilds once per mutant (`O(N)`) | **1 build** for all probe-compatible mutants |
| **Test runs** | Runs the whole suite per mutant | Skips provable survivors; runs **only affected tests** |
| **Output** | `MISSED src/lib.rs:2 replace >= with >` | *"Saw `age` = 17, 20 → add a test with `age` = 18"* |
| **Weak assertions** | Manual debugging | Effect trace (`with the mutant, ...`) + verified `assert_eq!` (`--rebuild`) |
| **Dependencies** | — | Pure Rust, **no AI, no SMT solver** |

---

## Quick start

Building `cargo tmt` requires Rust **1.88 or newer**. The crates it analyses are built with whatever toolchain is active for them.

**Platforms:** Linux and macOS are supported and tested. Windows is not supported: the code compiles there, but stopping a test's process tree on timeout or interrupt, sweeping leftover processes and `cargo nextest` runs are implemented for Unix only.

```sh
cargo install --locked targeted-mutation
cargo new --lib demo && cd demo
```

Put this in `src/lib.rs`:

```rust
pub fn is_eligible(age: u32) -> bool {
    age >= 18
}

#[test]
fn minor_is_rejected() {
    assert!(!is_eligible(17));
}

#[test]
fn adult_is_accepted() {
    assert!(is_eligible(20));
}
```

Run `cargo tmt`:

```text
$ cargo tmt --quiet
INPUT GAP  src/lib.rs:2:5
    age >= 18
  passes every test as: `age >= 19`, `age >= 20`  [re-run: tests pass]
  nearest values the tests passed: `age` = 17, 20
  reached by: adult_is_accepted, minor_is_rejected
  add a test with `age` = 18 if equality is reachable (the original gives true)
  id: input_gap|src/lib.rs|is_eligible|age >= 18|0

demo: 4 sites, 1 input gaps, 0 assertion gaps, 8 mutants run (6 killed), 0 sites unreached
$ echo $?
2
```

The `id:` line names the finding for `cargo tmt explain`, baselines and `// tmt:ignore` comments. The other examples in this document leave it out, and shorten long lists, to stay readable.

Add the exact test it asks for and re-run:

```rust
#[test]
fn eighteen_is_accepted() {
    assert!(is_eligible(18));
}
```

```text
$ cargo tmt --quiet
demo: 4 sites, 0 input gaps, 0 assertion gaps, 7 mutants run (7 killed), 0 sites unreached
$ echo $?
0
```

### Deeper bugs & verified witnesses (`--rebuild`)

Some wrong implementations can only be caught by building each source mutant separately — and with `--rebuild`, `cargo tmt` also synthesizes and verifies concrete distinguishing tests. Append a basis-points fee function and its tests to the same `src/lib.rs`:

```rust
pub fn fee(cents: u32, bps: u32) -> u64 {
    u64::from(cents) * u64::from(bps) / 10_000
}

#[test]
fn round_amounts() {
    assert_eq!(fee(10_000, 125), 125);
    assert_eq!(fee(20_000, 250), 500);
}
```

Plain `cargo tmt` finds nothing; `cargo tmt --rebuild` tries dividing before multiplying, runs a generated test against both versions, and gives the exact assertion to add:

```text
SURVIVOR  src/lib.rs:21:5
    u64::from(cents) * u64::from(bps) / 10_000
  passes every test as: `u64::from(cents) / 10_000 * u64::from(bps)` (divide before multiplying)
  verified on `fee(10080, 125)`: original returned 126, mutant returned 125
  The tests pass with the division by 10000 done first; this `cents` is not a multiple of it.
  add a test with `assert_eq!(fee(10080, 125), 126);`
  id: survivor|src/lib.rs|fee|u64::from(cents) * u64::from(bps) / 10_000|0
```

> **Security note:** `cargo tmt` builds and runs the target crate's tests and build scripts, just as `cargo test` does. Run it only on code you trust. Note also that a mutation can alter endpoint-selection branches (for example turning off a test fake override and falling back to a real service URL), so keep live credentials and reachable production endpoints out of your test environment.

---

## Understanding findings

| Finding | Meaning | What to add |
|---|---|---|
| **`INPUT GAP`** | No test passes a value separating the mutant from the original. | A test with the listed boundary input. |
| **`ASSERTION GAP`** | Tests execute the changed behaviour and still pass. | An assertion in one of the listed tests (guided by `with the mutant, ...`). |
| **`SURVIVOR`** | A source-built mutant (`--rebuild` / `--source-only`) passes all tests. | A test using the verified witness (if shown) or covering the mutated code. |
| **`UNTESTED CHANGE`** | With `--since REV` + rebuild mode, reverting a diff hunk still passes all tests. | A test that fails on the old code (or silence refactorings with `// tmt:ignore`). |
| **`UNREACHED`** | No test executes the site (shown with `--show-unreached`). Code that a `cfg` leaves out of the build is not among these. | A test reaching the branch/code. |
| **`UNSTABLE`** | A trace-predicted survivor failed on re-run. | Fix test nondeterminism first. |

Findings on the same source line are grouped into one block.

### Input gaps & impossible-value filtering

In `fixtures/eligibility`, the tests only pass `17` and `20` to `age >= 18`, so any threshold in `18..=20` behaves identically on every test. `cargo tmt` derives that range directly from the two nearest observations and names `age = 18`.

Values no input can produce are filtered out automatically: `blocks * 8` is always a multiple of 8, `flags & 0xF0` only has bits of the mask, and `n % 10` is strictly below 10. When no reachable value lies between the observed values — or when an expression cannot flip a comparison (`n % 10 < 10`, `flags & 0b1100 == 1`) — no bogus gap is reported. Reachability is derived from the expression's outer integer operation where tests executed it on primitive integers and the invariant holds under wrapping (power-of-two products, bit shifts modulo type width, bit masks, and remainders).

### Assertion gaps & effect tracing

`fixtures/batch-store` has an atomic batch commit whose test checks that a failing batch returns an error, but never inspects store state afterwards:

```text
$ cargo tmt fixtures/batch-store
ASSERTION GAP  src/lib.rs:33:9
    self.check_preconditions(batch)?;
  passes every test as: delete `self.check_preconditions(batch)?;`
  these tests run the changed code and still pass: tests::batch_writes_are_visible_after_commit, tests::commit_fails_when_an_update_target_is_missing
  with the mutant, `tests::commit_fails_when_an_update_target_is_missing` now runs `self.docs.insert(key.clone(), value.clone());` (src/lib.rs:59)
  add an assertion on what this code is responsible for
```

For each assertion gap, `cargo tmt` replays one surviving mutant with tracing on (`effects_of` in JSON) and compares its trace with the original run. Quick tests are replayed first and slower ones only while no effect was seen, so `effects` may name fewer tests than `tests`. When the mutant changes nothing observable in the trace, either the test ignores the mutated value, its assertion holds for both outcomes (`assert_ne!(bucket(3), "none")`), or the mutant is equivalent. If the replay cannot be compared, the finding says so and `effects_missing` in JSON (`effectsMissing` in SARIF) gives the reason: `timeout`, `test_failed`, `unable`, `incomplete_trace` or `budget` (the effect tracing budget ran out). A run that is interrupted during these replays has neither effects nor reasons.

---

## How it works

![How cargo tmt works pipeline](docs/images/how-it-works.svg)

1. **Instrument.** Rewrites comparisons, boolean operators, arithmetic/bitwise operators, ranges, `min`/`max`, `first`/`last`, match arms/guards, struct fields, return exits, and deletable statements into runtime-switched probes inside an isolated working copy. The crate is compiled **once**.
2. **Trace.** Runs the tests once and records per-test observations (for integer comparisons: nearest `lhs - rhs` on each side of zero and whether operands were ever equal).
3. **Plan.** Computes provable input-gap survivor ranges by interval arithmetic, excluding impossible values within the operand types (`x >= 0` for unsigned `x`, masks, remainders, etc.). By default one predicted survivor per gap is re-run to confirm (`--no-verify` skips this).
4. **Verify & Run.** Runs remaining mutants only against the tests whose observations change, stopping at the first failure. Survivors are traced to show downstream effects, quick tests first (`--no-effects` skips this).
5. **Source builds & witnesses (optional `--rebuild` / `--source-only`).** Code that cannot carry runtime probes (`const fn`, `const`/`static` initializers, `impl Iterator`, untyped literal pairs like `60 * 60`, complex compound assignment places like `*map.entry(k).or_insert(0) += 1`, secondary/shared targets, or probes dropped by repair) is compiled and tested per mutant. Without `--rebuild`, the summary tells you how many candidates need it.

### What is mutated

| Code | Mutants | Provable survivor when |
|---|---|---|
| `a < b`, `a >= 18` (integers) | shifted thresholds, negated operator | no test passes a value between old and new boundary |
| `x > 30.5` (floats) | `>=`, thresholds between nearest observed values | operands were never equal in any test |
| comparisons on other `PartialOrd` types | `<` ↔ `<=`, negation | operands were never equal in any test |
| `a == b`, `a != b` | negation, `true` / `false` | result was identical in every test |
| `a && b`, `a \|\| b` | ignored operand (`a && { b; true }`, `{ a; b }`), swapped operator | ignored operand never decided the result |
| `+`, `-`, `*`, `/`, `%` & compound assigns | two alternatives each (`+`→`-`,`*`; `-`→`+`,`/`; `*`→`/`,`+`; `/`→`*`,`%`; `%`→`/`,`+`) | both operators are defined and agree on every observed pair |
| `&`, `\|`, `^`, `<<`, `>>` & compound assigns | bitwise alternatives / `<<` ↔ `>>` | as above |
| `!x` (`bool`), `-x` / `-1` | `x`, `1` | always run |
| function bodies | return-type value replacements (`()`, `0`/`1`/`-1`, `bool`, `String`, `Option`, `Result`, `Vec`/collections, `Box`, tuples/arrays, `Default::default()`, plus `--error EXPR`) | always run |
| `match` arm guards | `true`, `false` | guard had the same value in every test |
| `match` arms before a catch-all | arm removed (falls through) | always run |
| struct literal field with `..base` | field omitted (falls back to `base`) | always run |
| `-> bool` / `-> Option<T>` normal exits | `true` / `false` (`bool`), `None` (`Option`) | function always returned that value |
| `a.max(b)`, `a.min(b)` (numbers) | swapped `min` ↔ `max` | operands were equal in every test |
| `v.first()`, `v.last()` (slice/`Vec`/array/`BTreeSet`) | swapped `first` ↔ `last` | no test passed more than one element |
| `s.starts_with(p)`, `s.ends_with(p)` (`str`/`String`) | relaxed to `s.contains(p)` | no test passed a string containing `p` away from that end |
| `s.replace(a, b)`, `s.replacen(a, b, 1)` (`str`/`String`) | swapped `replace` ↔ `replacen(..., 1)` | no test had `a` occur more than once |
| `x.clamp(lo, hi)` (numbers) | `x.min(hi)` (drop lower), `x.max(lo)` (drop upper) | no test crossed that bound (impure/panicking bounds use `--rebuild`) |
| `x.floor()`, `.ceil()`, `.round()`, `.trunc()` (floats) | two alternative rounding modes each | observed inputs gave the same rounded value under the alternative |
| `iter.all(f)`, `iter.any(f)` (`Iterator` with closure) | swapped `all` ↔ `any` | always run |
| `iter.position(f)`, `iter.rposition(f)` (`DoubleEndedIterator + ExactSizeIterator` with closure) | swapped `position` ↔ `rposition` | always run (reaching tests only) |
| `a.saturating_{add,sub,mul}(b)` ↔ `a.wrapping_{add,sub,mul}(b)` (integers) | swapped `saturating_*` ↔ `wrapping_*` | no test hit overflow or underflow |
| `s.trim()`, `.trim_start()`, `.trim_end()` (`str`/`String`) | `trim` → `trim_start`/`trim_end`; `trim_start`/`trim_end` → `trim` | no test had whitespace on the dropped side |
| `a.eq_ignore_ascii_case(b)` (`str`/`String`/`[u8]`/`u8`) | tightened to `a == b` | no test matched only when ignoring ASCII case |
| `x.abs()` (signed integers, floats) | dropped `.abs()` (`x`) | no test passed a negative value |
| `iter.take(n)`, `iter.skip(n)` (`Iterator` with `usize`) | `take(usize::MAX)`, `skip(0)` | `n` was always `usize::MAX` / `0` (otherwise run) |
| `x.to_be_bytes()`, `.to_le_bytes()`, `.to_be()`, `.to_le()` (multi-byte ints) | swapped BE ↔ LE | every observed value was byte-palindromic |
| `x.leading_zeros()`, `.trailing_zeros()`, `.leading_ones()`, `.trailing_ones()` (integers) | swapped leading ↔ trailing | leading and trailing counts agreed on every test |
| `break`, `continue` (unlabeled, value-less inside loops) | swapped `break` ↔ `continue` | always run (reaching tests only) |
| `[lit1, lit2, ...].contains(&x)` (2–8 distinct literals) | one element removed at a time | no test matched that literal element (non-`&expr` / `const` uses `--rebuild`) |
| `(a..b).contains(x)`, `(a..=b).contains(x)` (primitive ordered types) | inclusive ↔ exclusive end | no test passed `x == b` with `a <= b` |
| `a..b`, `a..=b` (integers / indexed slices) | inclusive ↔ exclusive end | always run (`for` loops, `&xs[a..b]`/`&mut xs[a..b]`/`xs[a..b].read_method()`, and `xs.get(a..b)`/`xs.get_mut(a..b)`; others use `--rebuild`) |
| `f(x);`, `check()?;`, `x += 1;`, `x = y;` | statement deleted | always run |

- Arithmetic on non-primitive types (`String + &str`, `Duration + Duration`) and `!` on non-`bool` types are left untouched.
- Enclosing sites do not repeat inner findings (if `a > 0` is always true, `a > 0 && b` does not emit a duplicate finding).
- Arguments inside `assert_eq!`, `assert_ne!`, `vec!`, `format!`, `print!`, `println!`, `eprint!`, `eprintln!`, `write!`, `writeln!`, `panic!`, `unreachable!`, `todo!`, `unimplemented!`, `format_args!`, and `matches!` are mutated; `assert!`, `debug_assert!`, and `dbg!` are skipped because they stringify their argument expression.
- Functions, `impl` blocks, and modules marked `#[mutants::skip]` (including inside `cfg_attr`) are skipped.
- Additional `bin` roots can carry their own probes when their required features are enabled. Roots shared with another target or using `no_std`, `no_main` or `no_core` are excluded from this additional instrumentation.
- Probes that fail to compile are dropped automatically and retried; `--rebuild` evaluates their source mutants individually.

### Verified witnesses (`--rebuild`)

When `--rebuild` (or `--source-only`) finds a surviving mutant in a library file, `cargo tmt` can synthesize and run a concrete distinguishing test in the working copy, reporting both observed outputs and an `assert_eq!` line (exposed as `findings[].witness` in JSON):

- **Slice searches & inclusive ranges**: two-match inputs distinguishing `position` vs `rposition`, and minimal edits to literal test slices for inclusive range bounds.
- **Bitmasks & Unicode length**: partial multi-bit masks (any-bit vs all-bit) and non-ASCII characters (`chars().count()` vs `.len()`).
- **Comparisons & sort keys**: swapping same-type integer parameters/fields across a boundary, and two-record inputs separating sort-key choices.
- **Post-failure state reads**: borrowing a read from a nearby test to check persisted state after a failing batch operation.
- **Integer rounding (`a * b / c`)**: trying `a / c * b` with the smallest non-multiple offset from an existing test call (`fixtures/rounding`).
- **Composite keys (`format!` / tuples)**: omitting each argument to detect map keys that never collide in tests (`fixtures/keyed`).
- **Paired endian codecs**: flipping byte order on both encode and decode to detect round-trip-only codec tests and suggest a fixed-bytes check.
- **Stronger assertions on existing test calls**: replaying unpinned calls (`assert_ne!(bucket(3), "none")`, `assert!(total(&[1, 2]) > 0)`, `let` bindings, including `super::f(...)` in `mod tests`) in place inside a copy of the test to suggest exact `assert_eq!` values (`witness.in_test`, `in_test_line`, `in_test_column`). When both original and mutant return the same multi-field `Debug` struct differing on one field (recursively), `cargo tmt` narrows and compiler-verifies the assertion to that field (`assert_eq!(quote(200, 3).fee, 600);`, recorded in `witness.field`) even without `PartialEq`.

<details>
<summary>Details: witness fixture examples and in-place assertion replay rules</summary>

Try the bundled witness fixtures directly:

```sh
cargo tmt fixtures/shapes --rebuild --lines src/lib.rs:4-9 --lines src/lib.rs:28-29
cargo tmt fixtures/shapes --rebuild --lines src/lib.rs:34-40
cargo tmt fixtures/operators --rebuild --lines src/lib.rs:72-74
cargo tmt fixtures/distinguishing --rebuild
cargo tmt fixtures/batch-store --rebuild --lines src/lib.rs:33
cargo tmt fixtures/rounding --rebuild
cargo tmt fixtures/keyed --rebuild
```

In-place assertion replay runs a copy of the test beside the original and records the value at the exact point of the call (preserving setup before and teardown after):
- Calls already pinned by `assert_eq!`/`assert!` (whose other side calls no function of the file), multi-line calls, closure/branch/loop calls, methods, generic/`async`/`unsafe`/`const` functions, and calls with non-literal arguments are skipped.
- Tests that are `#[ignore]`, `#[should_panic]`, return `Result`, or shadow the function name with a `let` binding are skipped.
- At most 4 distinct calls (deduplicated by normalized argument tokens) are tried per function; not active with `--literal-operators`.
- A test that depends on its own thread name or `line!()`, or holds a lock required by `Debug`, can differ in the copied test.

</details>

### PR-scoped analysis (`--since REV`)

The changes are those since the merge base of `REV` and `HEAD`, so `--since origin/main` is enough: what others merged into `main` meanwhile is not taken for a change of yours. Passing the merge base itself, as before, gives the same result. `REV` must name a single commit. A range (`A..B`) and anything that starts with `-` are refused, and so is a commit without a merge base (in a shallow clone, fetch the history first, for example with `fetch-depth: 0`). A tree object has no history and is compared as it is. `REV` is resolved once when the run starts, so commits made while it runs do not change what is compared. Changes inside git submodules are read in the submodule against the commit the outer repository records at `REV`. A changed `*.rs` file of the package that no module declaration or include leads to is reported as not evaluated (`change_not_evaluated` in `skipped`, counted in `mutants_not_evaluated`); exclude files that are deliberately outside the build, such as compile-fail fixtures, with `--exclude-file`.

Pass `--since origin/main` to scope analysis to lines changed in a pull request plus untracked files.

#### Untested changes (`--since` + `--rebuild` / `--source-only`)

Each diff hunk in production code is reverted to `REV`, built, and tested. Multi-addition hunks are also decomposed into independent AST sub-hunks (added `&&`/`||` conditions, added struct literal fields with `..base`, and added standalone statements), so an untested clause inside an otherwise-tested hunk is still caught. If every test still passes, the tests cannot tell the new code from the old:

```text
$ cargo tmt --rebuild --since origin/main
UNTESTED CHANGE  src/lib.rs:9:1
    now - used < 30 && created <= used
  passes every test with the code as it was: `let _ = used; now - created < 30`
  no test tells this change from the code as it was at 91e1dc927360: add one that fails without it
```

#### Weakened tests (`--since`)

When a file's inline tests (`#[cfg(test)]` / `#[test]`) changed since `REV`, `cargo tmt` inspects the whole file and re-runs surviving mutants in unchanged lines against the tests as they were at `REV`. Mutants the old tests caught are reported under `weakened` (and as `weakened-test` in SARIF):

```text
INPUT GAP  src/lib.rs:27:5
    age >= 18
  passes every test as: `age >= 19`, `age >= 20`  [re-run: tests pass]
  nearest values the tests passed: `age` = 17, 20
  add a test with `age` = 18 if equality is reachable (the original gives true)
  the tests as they were at e76c0bd70fff found this out: a change to the tests lets it through
```

<details>
<summary>Details: diff-revert and weakened-test edge cases</summary>

- Comment-only, whitespace-only, test-only, and trailing-comma-only hunks (in braces, brackets, and plain calls) are ignored. `#[doc = ".."]` passed to a macro counts as a token; doc comments do not.
- Test code is kept intact when reverting production hunks (mixed hunks with unequal old/new line counts are reported as not evaluated).
- Changes inside `cfg`-disabled code are skipped when the built tokens are identical (accounting for `line!`, `column!`, `#[track_caller]`, `RUSTFLAGS`, and build scripts).
- Hunks that fail to compile alone are retried together per file (and across files if needed).
- Changes are tried even where no probe site exists (e.g. constants), but are not tried with `--shard` or `--list`. In JSON they appear as `kind: "survivor"` with `change_since`.
- Weakened-test detection runs after changed-line (`scoped`) probe mutants so interrupting a long run still writes a partial report containing the changed-line results. It needs no `--rebuild` (costs extra builds only when an unchanged-line mutant survives current tests), preserves current test binaries to precheck earlier-test compatibility on the first unchanged-line survivor without extra instrumented builds, skips pre-existing gaps, falls back to changed lines when production changes make earlier tests incompatible (reporting `weakened_checks` in JSON, text, and Markdown), and exits `3` if earlier tests fail on a pure test-only change.
- The default `--weakened-tests=auto` checks all planned unchanged-line mutants up to `--max-weakened-mutants` (default `200`). It warns for oversized runs (at least 100 unchanged-line mutants and either at least 10× the scoped count, over the cap, or estimated at 5+ minutes). When the plan exceeds the cap, predicted gaps and sites reached by changed test functions get priority. Other candidates remain eligible up to the cap, so deleting a boundary call can still reveal a weakened test if another test reaches that site. If no current test reaches an unchanged site, the trace cannot detect the loss of its last call. Standalone `tests/*.rs` files are not traced back to library files.
- Use `--weakened-tests=changed-fns` to restrict checks to sites reached by changed test functions or unattributed worker threads. Edits outside test function bodies fall back to all sites. Narrowing reports `narrowed_out_sites` and `narrowed_out_mutants` for excluded work. Both narrowing and capping mark the evaluation as `"partial"` and preserve baseline entries, even when narrowing leaves zero mutants. Neither alone forces exit `3`. Use `--weakened-tests=all` to remove the default cap. An explicit `--max-weakened-mutants` still applies in every enabled mode. To skip these checks, use `--no-weakened-tests` or `--weakened-tests=off` (`weakened_tests = false` or `"off"` in `tmt.toml`).

</details>

---

## CLI & workflows

Run `cargo tmt -h` for a compact overview or `cargo tmt --help` for full descriptions, examples, and exit codes.

### Common recipes

```sh
# Current package (fast probe mode)
cargo tmt

# Pull request diff with source builds and verified witnesses
cargo tmt --rebuild --since origin/main

# Workspace streaming (preserves completed packages if one fails)
cargo tmt --workspace --format jsonl

# GitHub Code Scanning / SARIF 2.1.0
cargo tmt --format sarif > tmt.sarif

# CI sharding in source-only mode
cargo tmt --workspace --source-only --shard 0/4 --format json

# Migrating a cargo-mutants + nextest CI job
cargo tmt --source-only --literal-operators --test-tool nextest --nextest-profile ci

# Preview source edits without building or running tests
cargo tmt --list --format json
```

### Minimal CI setup

Emit a compact PR summary to `GITHUB_STEP_SUMMARY` and save machine-readable JSON in one run, gating new pull requests against a checked-in baseline:

```yaml
# .github/workflows/tmt.yml
name: Targeted Mutation
on: [pull_request]

jobs:
  tmt:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - uses: dtolnay/rust-toolchain@stable
      - run: cargo install targeted-mutation --locked
      - name: Run cargo tmt
        env:
          BASE_REF: ${{ github.base_ref }}
        run: |
          cargo tmt \
            --since "origin/${BASE_REF}" \
            --baseline .tmt-baseline.json \
            --markdown-summary \
            --json-out tmt-report.json \
            >> "$GITHUB_STEP_SUMMARY"
```

Record or refresh the baseline locally when accepting existing gaps:

```sh
cargo tmt --write-baseline .tmt-baseline.json
```

> **Note:** `--since` scopes mutations to changed production files and detects weakened inline `#[cfg(test)]` tests, but does not trace standalone `tests/*.rs` integration tests back to library files. For PRs that only edit `tests/*.rs`, pass `--lines <file>` for the critical library files you want to re-check.

### Exit codes

| Code | Meaning |
|---|---|
| **`0`** | The run is complete and no gap is left, or gaps do not fail the run (`--no-fail-on-gaps`). Also `--help`, `--version` and `--list-rules` |
| **`1`** | Analysis or CLI error (invalid arguments or configuration, baseline tests failed, build error) |
| **`2`** | Test gaps are left that neither the baseline nor `tmt:ignore` accepts |
| **`3`** | Incomplete evaluation (unstable predictions, `--audit` discrepancies, unconfirmed parallel timeouts, no mutants executed, a build of a mutant, change undone or witness that ended without a verdict in any mode, an unresolved external `SIGKILL`, a `--source-only` timeout or unevaluated mutant other than of code the build leaves out, or a file changed since `--since REV` that no analysis accounts for) |
| **`129` / `130` / `131` / `143`** | Interrupted by `SIGHUP` (`129`), `SIGINT` (`130`), `SIGQUIT` (`131`) or `SIGTERM` (`143`); partial report is emitted |

Precedence when multiple conditions apply: `129`/`130`/`131`/`143` (interrupted) > `1` (error) > `3` (incomplete, for any of the reasons above) > `2` (gaps) > `0` (clean). The members of a workspace are put together in the same order, in every format: a member in which no mutant was executed makes the run exit `3`, also when another member has gaps.

`--no-fail-on-gaps` (or `fail_on_gaps = false` in `tmt.toml`) turns `2` into `0` for runs that only inform; the findings are still reported. It changes no other code: a run that is incomplete or failed says so. `--fail-on-gaps` is the default and overrides the configuration; of the two options, the last one counts. In a workspace run each member goes by its own setting. Passing `--ignore-likely-equivalent` excludes single-edit, non-weakened `likely_equivalent` findings from the exit `2` gate while still reporting and tallying them.

Every JSON report records the decision in `gate`: `gate.exit_code` and `gate.reason`, one of `ok`, `only_ignored_likely_equivalent`, `gaps_not_gated`, `gaps_found`, `no_mutants_executed`, `incomplete_evaluation`, `unevaluated_changes`, `unstable_results` or `interrupted`. `gate.fail_on_gaps` says whether gaps could fail the run. `gaps_not_gated` means that there are gaps and they did not. `unstable_results` means that a mutant came out differently the second time, or that `--audit` found a discrepancy. `unevaluated_changes` means a file changed since `--since REV` that no analysis accounts for; it is listed in `skipped` with reason `change_not_evaluated`. A workspace or JSONL run with such a member exits `3`. `--list` is not affected. When a run is missing both, unevaluated mutants (`incomplete_evaluation`) come before unevaluated changes (`unevaluated_changes`); a `--source-only` run whose only missing evaluation is a changed file gives `unevaluated_changes`.

### Report counts & evaluation status

Every JSON report satisfies three exact accounting identities:

- `mutants_run == mutants_killed + mutants_survived`
- `mutants_timed_out <= mutants_killed` (`mutants_timed_out` is a subset of `mutants_killed`, not an additional bucket)
- `mutants_survived == survivor_breakdown.reported + survivor_breakdown.suppressed + survivor_breakdown.redundant_constant + survivor_breakdown.preexisting_unchanged + survivor_breakdown.unchanged_not_compared + survivor_breakdown.unconfirmed_gap`

| Field | Meaning |
|---|---|
| `mutants_run` | Evaluated mutants whose run completed (`Fail`, confirmed `Timeout`, or `Pass`). Excludes unbuilt, unviable, unable, and unconfirmed-timeout mutants. |
| `mutants_killed` | Subset of `mutants_run` caught by a test failure or confirmed timeout. |
| `mutants_timed_out` | Subset of `mutants_killed` stopped by the timeout limit. |
| `mutants_survived` | Subset of `mutants_run` that passed all selected tests (`mutants_run - mutants_killed`). |
| `survivor_breakdown.reported` | Surviving mutants emitted in `findings` (note that one finding can group multiple mutants at the same site, and unverified `--no-verify` input gaps contribute `0` here because no mutant was run). |
| `survivor_breakdown.suppressed` | Surviving mutants whose finding was suppressed by `// tmt:ignore` or `--baseline`. |
| `survivor_breakdown.redundant_constant` | Surviving mutants omitted because an enclosing or sole expression was already classified as constant in the tests. |
| `survivor_breakdown.preexisting_unchanged` | Surviving mutants in unchanged code (reached by changed tests under `--since`) confirmed to have also survived the earlier tests. |
| `survivor_breakdown.unchanged_not_compared` | Surviving mutants in unchanged code (under `--since`) that could not be compared against the earlier tests (e.g. earlier tests failed to build/pass or the rerun was unable/unconfirmed). |
| `weakened_checks` | Under `--since` when inline unit tests change, counts unchanged-line `sites`, `evaluated`, `killed`, `weakened`, `suppressed`, `incomplete`, `pending_comparison`, and `not_evaluated`. When `narrowed_to_changed_fns` is true, `narrowed_out_sites` and `narrowed_out_mutants` count exclusions separately from `not_evaluated` (zero counts omitted). Possible `skipped_reason` values include `capped` (limit reached), `no_matching_previous_tests` (no earlier test matched the filter), `disabled`, `source_only`, `incompatible_previous_tests`, `previous_tests_failed`, `previous_tests_timed_out`, and `previous_tests_unable`. |
| `survivor_breakdown.unconfirmed_gap` | Surviving confirmation mutants whose predicted gap was not confirmed (another confirmation mutant for the same gap was refuted or unevaluated). |
| `mutants_not_built` | Source-only mutants skipped because `--rebuild` was not passed. Those of code that this build leaves out are in `mutants_not_compiled` instead. |
| `mutants_not_evaluated` | Mutants that could not be evaluated (including `mutants_not_compiled`, unrepresentable probe ranges, unable runs, or unconfirmed timeouts). |
| `mutants_not_compiled` | Subset of `mutants_not_evaluated` whose code is not part of this build (a `cfg` that is off, a file of another target). They make `evaluation` `"partial"`, but do not by themselves make a `--source-only` run exit `3`, unless nothing else ran (`no_mutants_executed`). |
| `external_sigkills` | Unresolved external `SIGKILL` events during mutant evaluation, `--audit` or witness checks, including signals reported by nextest. A stopped witness check for an existing survivor leaves the original mutant totals unchanged. Auxiliary runs such as the earlier-test precheck do not add mutants. Omitted when zero. A successful retry or source evaluation with `--rebuild` clears that mutant from this count. Any remaining count gives exit code `3` with `incomplete_evaluation`. |
| `failed_builds` | Builds of a mutant, a change undone (`--since`) or a witness that ended without the compiler judging the code (stopped at the time limit, killed, failed in cargo, or still reused after the retry); omitted when zero. Their mutants are counted in `mutants_not_evaluated`, and the run exits `3` with `incomplete_evaluation` in every mode. |
| `unviable_edits` | When present, the file, line, column, byte offsets, original code, replacement and available compiler summary of each rejected individual source edit. Text reports show up to five such edits and five skipped entries, prioritizing compiler errors. Probe diagnostics appear in `skipped`. A build failure can disable several probes together, so a shared message does not establish that each edit fails on its own. |
| `unviable_mutants` | Candidate mutants rejected by the compiler (never counted in `mutants_run`). |
| `evaluation` | Omitted for a complete run (check `analysis.verified` separately for `--no-verify`). `"partial"` covers incomplete weakened-test checks, including narrowed or capped runs with zero mutants executed when no other failure prevented execution. It also applies when mutants ran but there were unbuilt or unevaluated mutants, failed builds, skipped sites, unparseable sources, unevaluated changes, uncompared survivors, unconfirmed timeouts, `--source-only` timeouts, unstable predictions, or `--audit` discrepancies. `"no_sites"` means there was nothing to mutate. `"no_mutants_executed"` takes precedence if nothing ran despite sites, skipped entries, unbuilt or unevaluated mutants, failed builds, interruption, or an earlier-test baseline failure. |

> **CI tip:** Running without `--rebuild` exits `0` when all evaluated probe mutants are killed, even if `mutants_not_built > 0`. Check `evaluation == null` (or pass `--rebuild`) when you want a CI gate to require that no mutants were left unbuilt.

### Configuration file (`tmt.toml`)

Project- and workspace-wide defaults can be stored in TOML instead of repeating CLI flags. The TMT tools for all languages share one file, each with a table of its own; `cargo tmt` reads `[rust]`:

```toml
# tmt.toml
[rust]
opt_level = 1
jobs = 4
locked = true
exclude_test = ["tests::slow_e2e"]
exclude_rule = ["match-arm"]
fail_on_gaps = true

# Per-package overrides (applied in both single-package and --workspace runs)
[rust.package.my-crate]
lib = true                  # test only the library target, like --lib
copy_fixture = ["fixtures/data"]

# For another tool: `cargo tmt` only checks that it is valid TOML
[go]
profile = "default"
```

A key is the name of the option with `_` for `-`. The exceptions are `verify`, `effects` and `weakened_tests` (for `--no-verify`, `--no-effects` and `--no-weakened-tests`), and options about a single run, such as `--since` or `--json-out`, which have no key.

`cargo tmt` looks in the target directory and then in each parent up to and including the directory that holds `.git`, so the file at the top of a repository with several languages is found from a Cargo workspace below it. Outside a repository the search ends at the nearest workspace root (`[workspace]` in `Cargo.toml`), and with neither above the target directory only the target directory itself is searched. On Unix, a file above the workspace root has to belong to you or root and must not be writable by group or others (mode `664`, which a `umask` of `002` gives, is an error; `chmod go-w` mends it). In each directory these names count:

- `tmt.toml`
- `.config/tmt.toml`
- `.cargo/tmt.toml` (only this tool)

The nearest directory with one of them decides, and files further up are not read as well. If one directory has more than one, `cargo tmt` exits with an error so the active file is never ambiguous. Pass `--config <FILE>` to load an explicit file or `--no-config` to disable auto-discovery.

- **Sections:** the top level may only have the tables `[rust]`, `[c]`, `[go]`, `[kotlin]`, `[swift]`, `[python]`, `[ts]` and `[fstar]`. Any other table is an error, since a misspelt `[rsut]` would otherwise be a run with the defaults. The contents of the tables other than `[rust]` are not checked.
- **A file for this tool alone:** a file without any of these tables may have the settings at its top level, with `[package.<name>]` for a package, as in earlier versions. The two forms cannot be mixed: once a file has a table for a language, a setting outside of `[rust]` is an error that says where it belongs.
- **Precedence:** built-in defaults `<` `[rust]` `<` `[rust.package.<name>]` `<` CLI flags. Upper layers replace scalar and array values (use `[]` to clear an inherited list), and explicit mode switches (such as `--source-only` overriding `rebuild = true`, or `--features` overriding `all_features = true`) clear the conflicting lower-layer flag automatically. Boolean settings enabled in the config (`quiet`, `rebuild`, `checkpoint`, `locked`, `doc`, …) have no negating CLI flag; only `--test-workspace=false` and `--no-fail-on-gaps` do. To run without them, use `--no-config` or `--config` with another file.
- **Relative paths:** `baseline` and `work_dir` resolve relative to the project directory holding the discovered config (or the directory of the explicit `--config` file; for `.config/tmt.toml` and `.cargo/tmt.toml` that is the directory above). In `--workspace` runs, a top-level `work_dir` serves as the shared parent directory (`<work_dir>/<member>`) while a per-package `[rust.package.<name>].work_dir` overrides that member's work directory individually (overlapping directories are rejected). Workspace-relative options (`test_wrapper`, `copy_fixture`, `copy_fixture_exclude`) remain relative to the workspace root; `copy_output_fixture` maps workspace-relative `FROM` to isolated Cargo output `TO`, and `stage_external` maps `SRC` to a parent-relative `REL` anchored at the isolated workspace copy.
- **Validation:** Unknown keys and sections, duplicates, values of a wrong type or out of range, NUL/control/BiDi characters (including TOML escapes), oversized files (> 1 MiB), and anything that is not a regular file (symbolic links and FIFOs included, also with `--config`; a `.config` or `.cargo` directory that is a symbolic link is not followed either, except with `--config`) are rejected with exit code `1`, also with `--quiet`. `--help`, `--version` and `--list-rules` do not read the file and work whatever is in it. `format` and `show_unreached` are not allowed in a table for one package. A `[rust.package.<name>]` section must name a package of the workspace: a name that differs only by `-`/`_`, by case, or by an `@version` suffix is an error that suggests the right one, and any other unmatched section is an error when the config lies inside the workspace (a warning when the file lies above the workspace root or was passed with `--config` from elsewhere, where it may serve several workspaces).

### Option reference

Options are grouped into the same six workflow sections shown by `cargo tmt --help`:

#### Target & Scope

| Option | Description |
|---|---|
| `[DIR]` / `-d, --dir <DIR>` | Directory of the Cargo package or workspace (default: `.`) |
| `-p, --package <PACKAGE>` | Workspace member to analyse (repeatable or comma-separated) |
| `--workspace` | Analyse all workspace members. A member without a lib or bin target, or without a test binary (such as `[lib] test = false`), is skipped with a note and does not decide the exit code, unless every member is skipped (exit `1`) |
| `--since <REV>` | Analyse only code changed since the merge base of `REV` and `HEAD`, plus untracked files |
| `--no-weakened-tests` | Skip unchanged-line weakened-test checks when unit tests changed under `--since` (alias for `--weakened-tests=off`; also `weakened_tests = false` or `"off"` in `tmt.toml`) |
| `--weakened-tests <MODE>` | Under `--since`, `auto` (default) keeps all unchanged-line candidates and prioritizes predicted gaps and sites reached by changed tests before applying the cap. `changed-fns` restricts sites to changed tests when possible, `all` disables the default cap, and `off` skips these checks. Also configurable as `weakened_tests` in `tmt.toml`. |
| `--max-weakened-mutants <N>` | Maximum number of unchanged-line weakened-test mutants to evaluate under `--since` (`>= 1`; default cap `200` on oversized `auto` runs; also `max_weakened_mutants` in `tmt.toml`) |
| `--lines <FILE:FROM-TO>` | Analyse only specific lines (`FILE:FROM-TO`, `FILE:LINE`, or `FILE`, package-relative or workspace-relative; missing files and out-of-range start lines exit 1; repeatable) |
| `--exclude-file <PATTERN>` | Exclude matching package-relative files from mutation (`*`, `?`, `**` globs; repeatable; also `exclude_file` in `tmt.toml`) |
| `--config <FILE>` | Load configuration from `FILE` instead of auto-discovering `tmt.toml` |
| `--rule <NAME>` / `--exclude-rule <NAME>` | Use only the mutants of these rules, or leave those of these rules out (repeatable; also `rule` and `exclude_rule` in `tmt.toml`). See [Rules](#rules) |
| `--list-rules` | Print the names of the rules with what each one does, and exit |
| `--no-config` | Disable automatic discovery of `tmt.toml`, `.config/tmt.toml`, and `.cargo/tmt.toml` |

#### Rules

Every mutant belongs to a rule, whose name the TMT tools share: `integer-threshold` moves a literal bound here and in the tools for other languages. `cargo tmt --list-rules` prints all of them. `--rule` and `--exclude-rule` choose among them:

```sh
cargo tmt --rule comparison-boundary --rule integer-threshold
cargo tmt --exclude-rule match-arm
```

- With both, `--exclude-rule` counts. An unknown name, or a choice that leaves no rule, is an error. The older form of a name with `/v1` at its end is accepted and never printed.
- A mutant can have two names. `x < 5` turned into `x <= 5` adds equality (`comparison-boundary`) and is also the bound moved by one (`integer-threshold`): the two are the same program. Either name selects it, and either name leaves it out.
- `pr-revert` is the rule that undoes one change of a pull request. It needs `--since` with `--rebuild` or `--source-only`, and does not go with `--shard` or `--list`.
- `comparison-margin`, `float-literal` and `logical-operand` need probes: asking for one of them with `--source-only` is an error, not a run without gaps. In a workspace, this and the condition for `pr-revert` are checked with the settings of each member, its `[rust.package.<name>]` included.
- Under a filter, `--source-only` counts only the sites that have a mutant of the rules to build. `condition-constant` is built for match guards and not for comparisons, so code without a guard has no site then, and the run exits `0`.
- With a filter, there are no warnings about `tmt:ignore` comments that match nothing or cover killed mutants: they may be meant for a rule that was left out.
- Generated witness tests follow the filter too. `--list --json` gives the rule of every candidate, and `analysis.rules` / `analysis.exclude_rules` in a report say what was chosen. Like `--lines`, a filter makes `--write-baseline` keep the entries that the run did not look at.

#### Mutation Mode

| Option | Description |
|---|---|
| `--rebuild` | Also build source-only mutants and synthesize/verify witnesses |
| `--source-only` | Build every supported mutant directly from source (use when tests clear env vars via `Command::env_clear()`) |
| `--list` | Preview source mutation candidates without building or running tests |
| `--error <EXPR>` | Also replace `Result` returns with `Err(EXPR)` (repeatable; e.g. `--error '"mutated".into()'`) |
| `--literal-operators` | Replace only the operator token without parenthesizing operands (`--source-only`); a left operand that ends in a cast is still parenthesized before `<` or `<<`, which would otherwise be read as generic arguments |
| `--shard <K/N>` | Select zero-based shard `K/N` (`--source-only`) |
| `--sharding <slice\|round-robin>` | Candidate distribution across shards (default: `slice`) |
| `--no-verify` | Trust the trace without re-running tests against predicted survivors |
| `--effects-budget <SECONDS>` | Limit wall time for survivor tracing per package (default unlimited, `0` skips all replays). Set `effects_budget` under `[rust]` or `[rust.package.<name>]` in `tmt.toml`. Skipped replays report `effects_missing: "budget"` without changing mutant verdicts. |
| `--no-effects` | Skip effect tracing on surviving mutants |
| `--audit <N>` | Self-check: re-run up to `N` survivors against all tests, rebuild & compare up to `N` probe mutants from source, and re-record traces to catch nondeterminism |

#### Test Execution & Selection

| Option | Description |
|---|---|
| `--also-test <PACKAGE>` | Also run tests from another workspace package (repeatable) |
| `--dependents` | Also run tests of every workspace package depending on the analysed one |
| `--test-workspace[=<BOOL>]` | Run tests from all workspace members against every mutation |
| `--doc` | Also run doc tests (recompiled per reached mutant; slower) |
| `--test-tool <cargo\|nextest>` | Select runner (`nextest` requires `--source-only`, Unix) |
| `--nextest-profile <PROFILE>` | Nextest profile to use with `--test-tool nextest` |
| `--isolate-tests` | Run one selected libtest test per process (standard libtest executables; no doc tests) |
| `--lib` | Test only the package's library target (also `lib = true` in `tmt.toml`) |
| `--bins` | Test all binary targets |
| `--test <NAME>` | Test only the specified integration test target (repeatable) |
| `--test-filter <PATTERN>` | Include libtest tests whose name contains `PATTERN` (repeatable) |
| `--test-target <TARGET>` | Select Cargo test artifact names to run and, where possible, narrow builds (`analysis.test_selection.build_scope`) |
| `--include-test <NAME>` / `--exclude-test <NAME>` | Include/exclude exact libtest names (repeatable; enables isolation) |
| `--include-ignored` | Also allow `#[ignore]` tests |
| `--test-wrapper <PATH>` | Workspace-relative wrapper executable invoked with each test binary and its args (preserves status and `TMT_*` env; remove `$TMT_UNABLE` before exiting to report an infrastructure failure as unevaluated instead of a kill; tests that mutate external state such as databases or containers should be idempotent across aborted/failing mutant trials or reset state in the wrapper) |
| `--wrapper-grace <SECONDS>` | Unix timeout SIGTERM grace period for `--test-wrapper` (default: `2`, `0` kills immediately; JSON reports always emit `wrapper_grace_outcomes: {"exited": N, "expired": M}` including zeros when `--test-wrapper` is configured; note that Rust test binaries exit immediately on SIGTERM without running `Drop`, and container session labels tied to the parent `cargo-tmt` process remain alive mid-run, so identify/reap per-trial containers by test PID or trial label in the wrapper) |

#### Output & Baselines

| Option | Description |
|---|---|
| `--format <text\|json\|jsonl\|sarif\|markdown\|markdown-summary>` | Output format (default: `text`). `--json`, `--jsonl`, `--sarif`, and `--markdown-summary` remain as shorthand flags. `markdown` emits GitHub-flavored Markdown with a per-file summary table; `markdown-summary` folds detailed findings inside `<details>` for compact PR comments. Text output prints each finding's stable `id:` for copy-paste into `cargo tmt explain`. |
| `--ignore-likely-equivalent` | Exclude single-edit, non-weakened `likely_equivalent` findings from the exit-code `2` gate (also configurable via `ignore_likely_equivalent = true` in `tmt.toml`). Findings are still shown and tallied as `(N likely-equivalent)`. |
| `--fail-on-gaps` / `--no-fail-on-gaps` | Whether gaps end the run with exit code `2` (default) or `0`. The last one counts, and both override `fail_on_gaps` in `tmt.toml`. See [Exit codes](#exit-codes) |
| `--show-unreached` | Also list mutation sites that no test executed (files where every site is unreached are also summarized in one line with an `--exclude-file` hint) |
| `-q, --quiet` | Suppress progress output on stderr (explicit timeout warnings still print) |
| `--baseline <FILE>` | Suppress findings already recorded in `FILE` |
| `--write-baseline <FILE>` | Write this run's findings to `FILE` for future `--baseline` runs |
| `--json-out <FILE>` | Also write the machine-readable JSON report to `FILE` regardless of stdout `--format` (the destination is checked before the run starts; if writing fails at the end, the stdout report is still printed and the exit code is `1`) |
| `--emit-todos <FILE>` | Write syntactically valid Rust `#[test] #[ignore]` stubs for findings to a brand-new file (refuses to overwrite existing files or symlinks, checked before the run starts; skips creating a file when there are zero findings, or when the run, or any member of a workspace run, failed or was interrupted: stderr then says `skipped writing FILE` and why). `--json-out`, `--emit-todos`, `--write-baseline` and the baselines in effect must name different files, hard links included; only a baseline that is also the `--write-baseline` file, and members sharing a baseline, are allowed. On a volume that ignores letter case (the macOS default), they must name files that differ in more than letter case: `Report` and `report` are one file there, and the run is refused before it starts |
| `cargo tmt explain <ID\|SITE> [--from FILE] [--format <text\|json>]` | Deep-dive into a single finding from a single-package JSON, workspace JSON, or JSONL report (or piped stdin) by exact `id`, `file:line:column`, `file:line`, or unique `id` prefix, showing survivors, observations/tests/witnesses, `likely_equivalent` details, and a copy-pasteable `// tmt:ignore[...]` directive. `--format json` prints `{"schema_version": 1, "findings": [...]}`, each finding with `package` and `ignore_comment` added, however many findings match. |

- **JSON schema & terminal safety:** Single-package JSON, `--list --format json`, `--workspace --format json`, and every `--format jsonl` record include a top-level `"schema_version": 1`. Members that a `--workspace` run skips are listed in `skipped_members` (`package`, `reason`: `no_lib_or_bin` or `no_test_binaries`, `message`), and as a record with `skipped_member` in JSONL. Test targets that run whole with a harness of their own are named in `analysis.custom_harnesses`. When baseline tests fail or exceed `--baseline-timeout`, `--format json` still emits valid JSON (`"evaluation": "baseline_failed"` with `baseline_timeout` or `baseline_failure`, completed baseline timings, and concise log summary) alongside exit code `1` instead of empty stdout. When stopped early by `SIGHUP`, `SIGINT`, `SIGQUIT` or `SIGTERM`, `cargo-tmt` still emits a partial report containing already-completed outcomes with `"interrupted": true` and `mutants_not_evaluated` (without overwriting `--write-baseline`) before exiting with `129` (`SIGHUP`), `130` (`SIGINT`), `131` (`SIGQUIT`) or `143` (`SIGTERM`); see [Exit codes](#exit-codes). When combining `timeout -s TERM` with redirected output, invoke `cargo-tmt` directly rather than through a shim or wrapper (such as `asdf`, `mise`, or `cargo run`) so the caller waits until the partial report finishes flushing. Terminal text output and stderr diagnostics sanitize ANSI escape sequences, control characters, BiDi overrides, and embedded newlines from untrusted project strings while keeping JSON/JSONL/SARIF lossless.
- **Phase timings:** A report with an evaluation has `timings`, the seconds each phase took by the clock: `setup_seconds`, `build_seconds`, `baseline_seconds`, `mutants_seconds`, `audit_seconds`, `effects_seconds`, `source_mutants_seconds`, `changes_seconds`, `witnesses_seconds` and `report_seconds`, which add up to `total_seconds` (`properties.timings` in SARIF). A phase with nothing to do is `0` or close to it; `--list`, selections without a site and `baseline_failed` reports have no `timings`. When present, `timings.mutants_detail` breaks out `premeasure_seconds`, `first_pass_seconds` and `recheck_seconds`. These are already included in `mutants_seconds`. The numbers differ from run to run: leave `timings` out to compare two reports.
- **Wide input gaps:** `survivor_count` on an input gap is always a number and stops at `u64::MAX` (18446744073709551615); when the gap lets through more, `survivor_count_exact` holds the exact total as a decimal string (`survivorCount` / `survivorCountExact` in SARIF).
- **Markdown and untrusted source:** Markdown output escapes text taken from the analysed source, so it cannot leave its code span or become markup when appended to `$GITHUB_STEP_SUMMARY` on `pull_request`.
- **Inline suppressions:** Add `// tmt:ignore <reason>` on the line itself (applies to that line only) or on a standalone comment line directly above (applies to the next line; block comments `/* ... */` are not directives). Prefer a standalone comment line directly above the target line when `rustfmt` might wrap long lines and move trailing comments onto another line. Narrow suppression by finding kind, 1-based column, and/or replacement mutation suffix with `// tmt:ignore[input_gap] <reason>`, `// tmt:ignore[@18] <reason>`, `// tmt:ignore[input_gap@18, survivor@32] <reason>`, or `// tmt:ignore[input_gap@5:trunc] <reason>` (supported kinds: `input_gap`, `assertion_gap`, `survivor`; hyphenated forms such as `input-gap` are also accepted). For multiline `&&` / `||` chains, each operator is reported at its own line and column so suppressions can target a single operator. Unknown scopes include a sanitized `did you mean` suggestion when close to a valid kind; unused directives on evaluated lines list any available `kind@COL` selectors on that line (alongside covered killed-mutation counts); and broad directives that suppress one finding while also covering killed mutations at other columns warn on stderr. Likely-equivalent rounding gaps (such as `floor` ↔ `trunc` on statically non-negative primitive-float expressions) are annotated with `likely_equivalent` and a copy-pasteable mutation-scoped `// tmt:ignore[input_gap@COL:trunc]` directive instead of being silently dropped. So are gaps that no input can close in this build: `|` ↔ `^` between constants without a common bit (`O_CREAT | O_TRUNC`), comparisons of constants with `size_of` and the like (`size_of::<usize>() < 8`; another target may differ), and comparisons of arrays without elements (`[u8; 0]`).
- **Stable baseline IDs, package scoping, partial merges & workspace support:** Baseline v3 identifies findings by `(kind, file, item, code, occurrence)` without line numbers or mutant wording, so findings survive edits and moves. Findings of one kind at one place (the values a function body is replaced by, the two bounds of a `clamp`, long expressions that are cut to the same code) each have an `id` of their own within the package: all but the first end in `~` and eight hexadecimal digits, which do not depend on the other findings (for generated witness tests and undone changes at one place, they can). An entry written by 0.29.0 or earlier under the id they shared still accepts the survivors it lists; writing the baseline again gives each finding an entry and keeps the `reason`. Where the code of an entry is cut, what survives can look the same for another finding, so `finding_variants` records what is accepted of which; earlier versions ignore that field. `--write-baseline` writes structured entries with context (`package`, `workspace_file`, `kind`, `file`, `line`, `item`, `code`, `survivors`) and a `reason` field, preserving existing non-empty `reason` values and out-of-scope entries during partial (`--lines`, `--since`, `--exclude-file`, `--rule`, `--shard`) or zero-site updates. Single-package baselines record top-level `package` metadata and fail with exit 1 if passed to a different package; `--workspace` runs support both shared baselines and per-package `[rust.package.<name>] baseline` entries in `tmt.toml` (legacy v2 string lists and v1 fingerprint arrays are still read; malformed or unreadable files are never overwritten). Suppressed findings do not affect exit status. Writers of one baseline exclude each other through a lock on its directory. Where the file system cannot lock directories (some NFS setups: EOPNOTSUPP, ENOLCK, EINVAL), the lock is the file `.<name>.tmt-lock` beside the baseline instead, for every writer on that file system alike; any other failure to lock the directory, such as a denial by AppArmor, fails the write. On NFS the directory lock is local to each client: writers of the same baseline on different machines are not excluded, and one can lose the other's update, so write a shared baseline from one machine at a time. A 0.25.2 writer that creates `.<name>.tmt-lock` after a 0.26.0 writer looked for it is not excluded either; do not write one baseline with both versions concurrently.
- **SARIF 2.1.0:** Emits repo-root-relative URIs, the end of each finding's code (`endLine`, `endColumn`) where it is known, the version of `cargo-tmt` (`tool.driver.version`), `partialFingerprints` (`tmtFindingId/v2`, the finding id without its `~` part, and `tmtFindingId/v3`, which also tells apart findings of one kind at one site and is unique among the results of one rule within a run; a `weakened-test` result carries the fingerprint of the finding it is about), `properties.analysis` / `properties.audit`, and rules for input gaps, assertion gaps, survivors, unstable predictions, weakened tests, and audit disagreements. With `--workspace`, emits one run per package (`executionSuccessful: false` on member errors).

#### Performance & Cargo Build

| Option | Description |
|---|---|
| `-j, --jobs <N>` | Mutants to run concurrently (default: `1`; raise only if tests use no fixed ports or shared files) |
| `--baseline-jobs <N>` | Concurrent baseline test binaries or isolated tests (default: `1`). Concurrent grouped libtest binaries divide available cores by the larger of the baseline and mutant worker counts, with at least two threads per binary. For `--source-only`, the full candidate catalogue caps the worker count even on resume. Mutant runs keep that count. This can exceed the core count. Doctests manage their own threads. Increase only when the runners can share their working directory and external resources safely. |
| `--baseline-timeout <SECONDS>` | Time budget per baseline trace invocation, in seconds (default: `3600`) |
| `--timeout <SECONDS>` | Per-runner timeout under a mutant (default: `5s + 5x` measured baseline. For parallel probes the first run gets `1s + 5x` the baseline or the shorter estimated time for the selected tests; a mutant that runs out of it is run again with the whole limit, which decides (see `--timeout-recheck`). Not with `--test-wrapper`, nextest, doctests or `--timeout-recheck none`; warns on stderr if baseline meets/exceeds an explicit limit) |
| `--timeout-recheck <serial\|none>` | Recheck parallel worker timeouts (`serial`, default) or leave unconfirmed (`none`, exits `3`). Rechecks run alone by default. With at least four jobs and four cores, likely endless loops can be rechecked up to four at a time (Linux and macOS), other than those that hold 256 MiB of memory or more |
| `--checkpoint [FILE]` | Append and resume completed outcomes via `FILE`, or via `checkpoint.jsonl` in the work dir when no file is given (`--checkpoint FILE` and `--checkpoint=FILE` are the same; give the directory to analyse before it, or with `--dir`). `FILE` is created if there is none. It must be a regular file with one name: a directory, FIFO, symbolic link or (on Unix) hard link is refused before anything is built, and so is a file inside the work dir other than its `checkpoint.jsonl`. Reserve `FILE.key` for the key (`checkpoint.key` for a file named `checkpoint.jsonl`). The key must be a regular file of exactly 32 bytes. On Unix it must belong to you, have no hard links and grant no permissions to group or others (normally mode `0600`). Any file meeting these conditions is treated as a key. The log, the key and files beginning with `.FILE.tmt-compacting-` are excluded from the working copy. The tool reserves names containing `.tmt-compacting-` for temporary files and removes interrupted compactions. On Unix a second run cannot use the same `FILE` concurrently. Windows does not enforce this lock. Only the option takes a path: `checkpoint = true` in `tmt.toml` uses the work dir. Results are reused only when source, dependency manifests, selection, tools, and environment match, every environment variable included: a run that does not reuse the last recorded run says which inputs and which variables changed; the log is compacted when it is opened, so it does not grow with every change of settings; after `SIGINT`/`SIGTERM` or unevaluated outcomes, re-running with the same `--checkpoint` and work dir reuses completed outcomes and evaluates only the remaining ones |
| `--opt-level <0..=3>` | Override optimisation level for test builds (greatly reduces probe overhead in tight loops) |
| `-F, --features <FEATURES>` / `--all-features` / `--no-default-features` / `--locked` | Forwarded to every Cargo command in the run |

#### Work Directory & Fixtures

| Option | Description |
|---|---|
| `--work-dir <DIR>` | Isolated working copy and build directory (default: `<target-dir>/tmt`; locked throughout execution and kept between runs for incremental rebuilds) |
| `--stage-external <SRC[=REL]>` | Stage an external parent-relative path into the isolated work copy (repeatable): either `PATH` (e.g. `../../proto`) or `SRC=REL` (e.g. `/abs/proto=../../proto`), where `REL` ascends above the workspace via `..` (also `stage_external` in `tmt.toml`) |
| `--all-files` | Also copy gitignored files (still excludes `.git`, `node_modules`, and build caches) |
| `--git-index` | Create an independent Git index in the working copy for commands like `git ls-files` |
| `--copy-fixture <PATH>` | Copy a specific workspace-relative gitignored file/directory (e.g. `sdk/node_modules`; repeatable) |
| `--copy-fixture-exclude <PATH>` | Omit an entry from `--copy-fixture` (repeatable) |
| `--copy-output-fixture <FROM=TO>` | Stage a workspace file/directory under isolated Cargo output (e.g. `tools/runner-node=debug/runner-node`), protecting unmanaged files and rejecting case-only collisions |

> Your source tree is never modified. In a Git repository, only tracked/unignored files are copied (symlinks to regular files are materialized; directory symlinks are followed only inside the workspace), Cargo intermediates stay inside the work directory even if `build.build-dir` is configured, and external path dependencies are rewritten to absolute paths. When no existing `proptest-regressions` files are present in the workspace copy (and neither `PROPTEST_DISABLE_FAILURE_PERSISTENCE` nor a non-empty `TMT_KEEP_PROPTEST_PERSISTENCE` is set), `cargo-tmt` sets `PROPTEST_DISABLE_FAILURE_PERSISTENCE=1` so failing mutant runs do not accumulate regression seeds in the isolated copy; workspaces with committed `proptest-regressions` files keep them enabled so existing regression cases continue to run (set `TMT_KEEP_PROPTEST_PERSISTENCE=1` to opt out when using a custom persistence path).

---

## Soundness, speed & prior work

### What "guaranteed to survive" rests on

- **Deterministic tests.** Predictions come from one traced run; by default one survivor per gap is re-run and mismatches report `UNSTABLE` (exit `3`).
- **Side-effect preservation.** Probes evaluate every operand once in original order and drop temporaries where the original drops them (`fixtures/semantics` tests this). `a && { b; true }` still evaluates `b` when `a` is true.
- **Consistent `PartialOrd`.** Comparisons call `partial_cmp` once and derive `<`/`<=`/`>`/`>=` from it.
- **Mathematical integer thresholds.** `a >= b - 1` (reported as `(without overflow)`) compares mathematical values; overflow and division by zero are never assumed equal.
- **Float precision.** Float thresholds are computed in `f64` (may differ in the last ULP for `f32`).
- **Machine-checked invariants.** Core planner soundness, crash recovery, checkpointing, and process-cleanup protocols are verified with Lean 4, PICT, `proptest`, and TLA+ — see [formal/README.md](formal/README.md).

### Why it is fast

- One instrumented build carries all probe-compatible mutants, toggled by environment variables.
- Provable input-gap survivors are computed analytically instead of tested one by one.
- Remaining mutants run only against tests whose observations changed, stopping at the first failure.
- Loop-heavy probes batch narrowing distances per thread (flushed on thread exit and every 20 ms) and skip recorder locks when observations are unchanged. Using `--opt-level 1` eliminates almost all probe overhead in tight loops (measured 13× → ~1× unrecorded, 170× → 13× while recording).
- Incremental working copy rewrites only changed instrumented files, and `--since` / `--lines` narrow work to code under review.

### Compared with `cargo-mutants` & prior work

`tests/parity.rs` checks `cargo tmt` against stored `cargo-mutants` 27.1.0 mutation lists across eight fixture crates (plus any crate on request), and adds trace-driven mutations (shifted boundaries, ignored `&&`/`||` operands, post-body `bool`/`Option` exits, deleted statements, `min`/`max`, `first`/`last`, and range ends).

The idea of generating mutants using test observations is known as *test-aware mutant generation*. Related lines of work include SEMu (symbolic execution to kill surviving mutants), DSpot (assertion amplification), the W-method (complete test suites for finite state machines), and Meta's ACH (LLM-generated mutants with tests that kill them). `cargo tmt` occupies the **solver-free, AI-free** corner of that space: read the trace and do interval arithmetic. Rather than comparing raw mutation scores across tools with different mutant sets, this project optimizes for catching real bugs per minute of CI time.

---

## Limits

### Scope, syntax & types

- **Module discovery & targets:** Follows explicit `mod` declarations and literal `include!` paths. Secondary targets and modules shared by multiple targets need `--rebuild` or `--source-only` (unbuilt files are reported as unevaluated at file granularity). Under `--since`, a crate whose production code includes a file through an expression that cannot be followed (other than one from `OUT_DIR`) has every changed source file outside the analysed code reported as not evaluated, tests included; use `--exclude-file` for test-only files you do not want reported.
- **`i128` and `u128`:** Outside the probe runtime's integer specialization (`i8`..`i64`/`isize`, `u8`..`u64`/`usize`). Comparisons fall back to general ordering checks (`<` vs `<=` and negation without shifted boundaries), and `i128`/`u128` arithmetic, bitwise, range, and `min`/`max` probes pass through unmutated. Use `--source-only` to mutate `i128`/`u128` operations directly.
- **Floats & non-numeric types:** Float gaps are reported only while no test compares equal operands (rounding-distance thresholds after that are not reported). Float input gaps are computed in `f64`. Next to a literal that is an `f32`, by its suffix (`1.0_f32`) or because the tests' run compared it with one, the suggested value and the moved literal are rounded to `f32`. Where two `f32` variables are compared, a reported float shift or suggested difference may not be one that two `f32` values can make. Non-numeric `PartialOrd` types check `<` vs `<=` and negation only.
- **Compile-time & unsupported syntax:** Inline `const` blocks, array lengths, enum discriminants, const generics, `const fn`, and constant initializers require `--rebuild` or `--source-only`. Files starting with a BOM or `#!` line are not instrumented. Casts are not mutated. Functions returning `impl Trait` (other than `impl Iterator`) cannot have synthetic body replacements. Result probes for `bool`/`Option` require observable exits (omitted when `return`, `?`, or an unexpanded macro could bypass them). Macro shadowing is recognized only for top-level definitions in the same file.
- **Ranges, `min`/`max`, and `first`/`last`:** Range probes apply directly in `for` loops (with non-literal bounds) and in simple indexed expressions (`&xs[a..b]`, `&mut xs[a..b]`, or `xs[a..b]` with a read-only slice/string method and pure bounds); other ranges need `--rebuild`. `a..b` at `T::MAX` in a `for` loop cannot be probed as `a..=b` and is reported as not evaluated (handled by `--rebuild`). `a.max(b)`/`a.min(b)` borrow `a` (non-`Copy` by-value types like `String` are left untouched). `v.first()`/`v.last()` target slices, `Vec`, arrays of length ≥ 2, and `BTreeSet` (by-value iterators and `&mut` receivers need `--rebuild`).
- **`!=` guards and primitive names:** The `!=` guard trusts an operand declared with a primitive type name (such as `f64`) unless the same file gives that name to something else: a type alias, a `use` (also `as`), a struct, enum, union or trait, or a type parameter. A name brought in by a glob import (`use model::*`) is not seen, so such an operand still counts as primitive. A name given anywhere in the file, even inside a `#[cfg(test)]` module, stops the guard from counting for that name in the whole file, which only keeps more mutants. For other operands (fields, variables bound by a pattern), the guard counts where the trace saw numbers on both sides; mutants built from source (`--source-only`, `--rebuild`) have no trace, and `i128`, `u128` and `bool` fields give it no value, so there the equal case is still reported.
- **Test targets with `harness = false`:** Such a program is first asked for its tests (`--list --format terse`). If it lists them as libtest does, and also lists only those named with `--test-threads=N --exact <names>`, it is run like a libtest program: each mutant against the tests that reach it. Otherwise it is run whole and without arguments, as by `cargo test`, and a note says so. (A program that ignores its arguments answers by running once more.) Where tests are selected (`--isolate-tests`, `--include-test`, `--test-filter`, `--exclude-test`, `--include-ignored`), each test is run by itself, and it is enough if the program goes by one name (`libtest-mimic`). A selection of tests by name applies to such programs only; `--include-test` and `--test-filter` leave out the others. Listing tests has the limit of `--baseline-timeout`.
- **Code under a `cfg`:** Code that the build leaves out is reported in `skipped` as `source_not_built`, in every mode, and never as a survivor. It is neither unreached nor waiting for `--rebuild`, and does not decide the exit code while other mutants ran. Features, `debug_assertions` and, without `--target`, the settings of the target (`unix`, `target_os`, ...) are known, and a module file that no built target reads is left out whatever its `cfg` is. Code under any other setting (`target_feature`, a `--cfg` of your own) within a file that is compiled counts as unreached, and with `--source-only` and `--rebuild` it is built and run like the rest, so a mutant in a branch that is off can still be reported as a survivor. `--list` builds nothing and lists code under every `cfg`.
- **Global allocators:** The global allocator is recognised one file at a time. An `unsafe impl GlobalAlloc` (under any path or `use` name) or an `unsafe impl` for the type of a `#[global_allocator]` static gets no probes and is mutated by building. But an impl in another file than its static, whose trait is imported there under another name or re-exported, is still probed. So are ordinary functions the allocator calls. Such a probe stands aside while the runtime allocates, but if the allocator holds a lock of its own while it calls an instrumented helper, the runtime can allocate inside that probe and the allocator then waits for its own lock. Mark such helpers (or the allocator's module) `#[mutants::skip]`, or leave their file out with `--exclude-file`. The same goes for a `LazyLock` that the allocator reads and whose initializer is written in another file: its closure is probed there, and a probe that allocates during the first allocation waits for that `LazyLock`.
- **Unreachable equality.** A surviving `<` to `<=` mutation shows that the tests did not distinguish equality. Even a verified survivor cannot establish that equality is possible. For example, a scheduler may exclude the first deferred job from the candidate list while other jobs at that time have different IDs. To record this invariant, run `cargo tmt --write-baseline gaps.json`, locate the finding by its `id`, and set its `reason` to the explanation. Keep only the entries you intend to accept before using `--baseline gaps.json`. Rewriting the baseline preserves reasons for matching IDs.
- **Duplicate/equivalent mutants:** A body replaced by `true` and an exit replaced by `true` can be reported together on the same line. Equivalent mutants (`a >= b` in `max(a, b)`, compile-time-constant operands) are not always eliminated.

### Tracing, threads & determinism

- **Worker thread pools (`tokio`, `rayon`) & spawned threads:** Observations on threads whose names do not match libtest test names — including shared worker pools such as `tokio` and `rayon`, spawned threads, and all doc tests — cannot be attributed to one test and fall back to running the mutant against the whole test binary. Use `--isolate-tests` when per-test attribution or process isolation is needed.
- **Thread name collisions:** A user-spawned thread named identically to another test in the same binary is attributed to that test (`--audit` detects this).
- **Processes and long-lived threads:** The test binary keeps the lines of its trace in a buffer and writes them when it exits, those of threads still running included. A test that ends the binary successfully without a normal exit (`_exit(0)`, `exec`) loses what was recorded in the last 20 ms. A program that a test starts may be killed at any moment, so it writes each line at once (slower in loops on the main thread and unnamed threads). Its named threads that are still running when it exits may omit nearer values they saw in their last 20 ms; the site and its outcomes are in the trace, so such a gap only looks wider, and re-run verification surfaces any misprediction as `UNSTABLE`. Any thread may also lose the one observation it is recording at the moment of the exit. If that was a site's only observation, the site counts as unreached: it is listed under `unreached` (shown with `--show-unreached`) instead of being reported with its gap, it does not affect the exit code, and no mutant is run to confirm it, so `UNSTABLE` does not apply. If it was the only observation of one outcome, the site is reported as one-sided.
- **Environment clearing & `fork`:** Subprocesses clearing environment variables (`Command::env_clear()`) bypass probes (use `--source-only`). Code running in a forked child before `exec` (`pre_exec`) is not traced (to avoid deadlocking on inherited runtime locks), though active mutants still apply there. The exception is a child forked before its parent reached any probe: it starts the runtime as a process of its own, and allocates doing so. A mutant of a range that cannot be evaluated there (its end is the largest value of its type) reads the environment to say so, which allocates as well.

### Evaluation semantics & probes

- **Constant replacement & struct base evaluation:** Match guard probes short-circuit before evaluating the guard expression (matching source replacements even when a guard has side effects). Other probed constant replacements still evaluate operands/bodies, and probed struct-field omission evaluates `..base` twice (`--source-only` removes the field and evaluates `base` once).
- **Indexed ranges.** For indexing, `get` and `get_mut`, runtime probes skip range bounds with potentially overloaded operators and field bounds on unknown receivers. These expressions can invoke user code through implicit dereferencing or overloaded operators. Simple field bounds and integer offsets remain eligible on known slice or string references. Unchanged-line weakened-test checks only cover probe sites. Use `--rebuild` or `--source-only` to evaluate these source mutations.
- **Drop order & `DerefMut`:** Two edge cases differ from uninstrumented code: a temporary with a `Drop` impl inside a struct field with `..base` drops before the next field, and a probed compound assignment evaluates its value before its place, as the language does for primitive types: for `*p += f()` on a type with an overloaded `+=` (a `String`, a `Wrapping`), the uninstrumented code evaluates `*p` first, which shows only when `DerefMut` of `p` has an effect that `f()` can see, or when `f()` changes which place `*p` is (it repoints a pointer that `p` reads through).
- **Lints & compiler flags:** Builds in the working copy run with `--cap-lints=allow`, so lints the crate denies or forbids (`[lints]`, `#![deny(warnings)]`, `RUSTFLAGS=-Dwarnings`) refuse neither probes nor mutants. This includes lints the compiler denies by default, such as `arithmetic_overflow`: a mutant that only such a lint would refuse is built and run. The flag is added to the source of flags cargo already uses (`CARGO_ENCODED_RUSTFLAGS`, `RUSTFLAGS`, or the `target` and `build` tables of `.cargo/config.toml`), whose flags stay in effect.
- **Columns:** Probes and source mutants preserve line numbers (`line!()`) but not column numbers (`column!()`).

### Process cleanup & timeouts

- **Leftover processes:** Each test run opens and locks a file that whatever it starts inherits; processes still holding that locked file after the run ends are stopped (requiring `/proc` on Linux or `lsof` elsewhere). A process that merely opened the file by its name, such as a file watcher, is never stopped; where the system does not report who holds the lock, nobody is stopped and the run notes that somebody was left. Only holders that started at or after the run are stopped; on Linux, process starts are known to a clock tick (usually 10 ms), so a process of the same user that started in the same tick as a run, opened that run's private mark and locked it, can be taken for something the run left, and on macOS, where starts are told by the time of day, processes the run starts after the clock was set back look older and are left running (the run says that something was left). Set `TMT_LEAVE_PROCESSES=1` to opt out. Daemons that close inherited FDs (e.g. Python `subprocess` defaults) are not tracked. A process of the same user that starts after a run of the tests, opens that run's private mark file by its name and locks it can be stopped together with what the run left; nothing does that except a deliberate use of the run's file. On macOS a holder is signalled by its process ID after it was checked, so if it exits and its ID is reused in between, the signal can reach the new process (Linux signals the checked process itself through a pidfd). The work directory must be on a file system that can lock files (`flock`); on one that cannot (NFS without its lock service), the run stops at once with `No locks available`: use a local `--work-dir`. If locking a run's mark file fails later on (`ENOLCK`), that run's leftover processes are not stopped, and a warning says so once.
- **Signals and the end of `cargo tmt`:** `SIGINT`, `SIGTERM`, `SIGHUP` (a closed terminal or a dropped SSH session) and `SIGQUIT` stop the run cooperatively: running tests are stopped and reaped before `cargo tmt` exits (`SIGINT` and `SIGTERM` are handled even if they were ignored when `cargo tmt` started; `SIGHUP` and `SIGQUIT` that were ignored then, as under `nohup` or for a shell's background job, stay ignored. On Linux architectures other than x86, x86_64, aarch64, arm and riscv64, `cargo tmt` cannot read a signal's disposition without changing it, so `SIGHUP` and `SIGQUIT` are briefly ignored while the handlers are installed, and one that arrives in that moment is lost). If `cargo tmt` itself is killed with `SIGKILL` or by the OOM killer, Linux also stops its direct children; on macOS a test that was running may keep running and must be stopped by hand.
- **Parallel source builds:** With `--rebuild` or `--source-only`, regular source mutants get one worker per eight pending candidates, capped at four workers and `--jobs`. Fewer than 16 candidates run directly in the working copy. Parallel workers have separate build directories and share vendored sources referenced by relative Cargo source directories inside the working copy.
- **Library tests first:** When the library tests detect a source mutant before the other targets are built, tmt checks that the remaining targets compile. The default selection runs `cargo check --tests --bins --examples`. When that can check extra targets, such as an ordinary binary without integration tests, a failed check is confirmed by the full test build. Explicit selections check ordinary binaries needed by integration tests and benches, and check only explicitly selected binary and example harnesses under `--profile=test`. A check can miss errors that arise only during code generation or linking.
- **Builds of source mutants:** With `--rebuild` or `--source-only`, a mutant is judged only by a binary that cargo rebuilt from it; if cargo reuses an earlier build (a file system that keeps whole seconds, a clock set back), the file is made newer and the build retried once, and otherwise the mutant is reported as not evaluated and counted in `failed_builds`, which keeps the run from passing. A mutant build is stopped after ten times the longest build of the crate seen so far (at least two minutes) and reported as not evaluated and counted in `failed_builds`, with the same check and limit for the changes `--since` undoes and for the tests as they were.
- **Output held open by a helper:** A process that a cargo command starts in a process group of its own and that keeps the command's output open makes that command fail 5 seconds after it ends. One thread of tmt then stays blocked on the open pipe until that process closes it or tmt exits, so a long campaign whose builds keep leaving such processes accumulates threads and open pipes.
- **Work-directory lock held by a helper:** Commands that the tests or a build start inherit the lock of the work directory. A helper that a build leaves running in the background (a daemon started by a build script or wrapper) keeps holding it after `cargo tmt` ends, and the next run on the same `--work-dir` fails with "another tmt run is using". Stop the helper, or use another `--work-dir`.
- **Rebuilding the current tests after the weakened-test check:** If, after the check of weakened tests, the crate cannot be rebuilt with its current tests (the build is stopped at its limit or fails without a compiler error), the mutants that follow would run against the wrong binaries. They are counted as not evaluated, the build is counted in `failed_builds`, and the run gives a partial report with exit `3`. Rerun it; with `--checkpoint`, the outcomes already reached are kept.
- **Refusals are told by where the compiler's errors point:** A mutant counts as refused by the compiler (unviable) when the compiler gives an error at a file of the workspace, with or without an error code and in whichever file it shows. That includes a file inside the work copy named by an absolute path, as with `include!(concat!(env!("CARGO_MANIFEST_DIR"), ...))`. The exception is an error that carries an I/O failure (its text contains `(os error `) or a crate that could not be loaded (`E0460`, `E0461`, `E0462`, `E0463`, `E0514`, `E0786`). Any other failed build counts as a failed build, so the run exits `3`: an error with no location, or only in a dependency or the standard library, a linker error, a full disk, a file that could not be read.
- **A module file that disappears during the run is taken for a refusal:** rustc reports the missing file as `E0583` at the `mod` item in the workspace, without an I/O error, so the mutant built then counts as unviable rather than as a failed build.
- **Proc macros that reach outside services:** A proc macro that reports a failure of its environment as a compile error at its call in the workspace (an online `sqlx::query!` that cannot get a database connection) gives an error without a compiler error code. A mutant whose refusal includes such an error is counted as unviable only after the code without the change has built and the mutant has been refused again with the same errors (up to two more builds, or three when the library-first path must first reproduce the rejection in a full build). Otherwise it is a failed build, the mutant is not evaluated, and the run exits `3`. A service that fails, recovers and fails again exactly between those three builds can still make one mutant count as unviable, and so can a compiler cache (a `RUSTC_WRAPPER` such as sccache) that answers the build of the unchanged code from before the outage. Building such crates offline during a campaign (for SQLx, `SQLX_OFFLINE=true` with the prepared query data) avoids both the extra builds and that case.
- **Doctest-only proc macros and `include_str!`:** A proc macro used only by a doctest, whose expansion loops under a mutant, is stopped by the test timeout of `cargo test --doc` and is counted as killed (the build of the tests, `cargo test --no-run`, does not expand doctests). A `.rs` file that a test of another package reads only through `include_str!`/`include_bytes!` is not known to be compiled by that package: with `--also-test`, if cargo reuses that test's build after the file changed, the result can be a false survivor.
- **External SIGKILL:** On Unix, tmt recognizes a direct runner signal and requests nextest failure statuses even when its profile hides them. Mutant runs suppress captured test output so printed text cannot supply a verdict. A genuine failed test takes precedence. With rechecks enabled, a parallel run stopped by an external `SIGKILL` is retried alone. This retry does not increment `timeout_rechecks`. A signal that remains unresolved leaves the mutant unevaluated and out of the checkpoint. Check memory pressure and try fewer jobs before resuming. A doctest driver or shell wrapper that translates the signal into an ordinary exit code such as 101 or 137 can still look like a test failure. If a failing nextest log cannot be read or contains no identifiable failure, tmt leaves the mutant unevaluated.
- **Parallel timeouts:** With `--jobs N`, each test binary shares cores (at least 2 test threads) and parallel timeouts are rechecked by default (`--timeout-recheck serial`), each with the whole limit. With four or more jobs and four or more cores, mutants that seem to be endless loops can be rechecked concurrently, up to half the jobs, half the cores or four mutants, whichever is least (Linux and macOS): one thread of the test program computed whenever it had a processor. Such a timeout counts only if one thread then used the processor for (nearly) the whole limit: neither the time of other threads nor that of waiting for a processor is added. A mutant that waited there (for a lock, a port, or a processor) is run once more by itself. A mutant whose test program held 256 MiB of memory or more when it was first stopped is only rechecked by itself, so that two of them do not fill the memory. With `--timeout`, `--test-wrapper`, nextest or doctests, and on systems other than Linux and macOS, all are rechecked one by one. Heavy external machine load can still cause slow mutants to time out (counted as killed in probe mode, or exit `3` in `--source-only`).

---

## Changelog & contributing

- Release history: [CHANGELOG.md](CHANGELOG.md)
- Stability: the supported interfaces are the command line, `tmt.toml`, and the JSON/JSONL/SARIF output. The `targeted-mutation` library target is an implementation detail of `cargo-tmt` and is exempt from SemVer.
- Building, testing, and releasing: [CONTRIBUTING.md](CONTRIBUTING.md)
- Formal verification models: [formal/README.md](formal/README.md)

## License

Apache License, Version 2.0. See [LICENSE](LICENSE).
