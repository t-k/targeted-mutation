//! Turns planner results into findings a person can act on: which wrong implementation
//! survives, and which input or assertion would catch it.

use serde::Serialize;
use std::path::PathBuf;

use crate::instrument::{ArithOp, Fixed, LiteralSide, Site, SiteKind};
use crate::plan::{CmpOp, InputGap, LogicGap, Mutation, Obs};

/// Top-level JSON/JSONL schema version emitted by `tmt`.
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Location {
    pub file: String,
    pub line: usize,
    pub column: usize,
    pub code: String,
    /// The function or constant the code is in (`Store::commit`); empty where unknown.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub item: String,
    /// What the finding at this place is known by across runs: see [`finding_id`].
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// Line and column just past the code, both from 1. Only SARIF has them.
    #[serde(skip)]
    pub end: Option<(usize, usize)>,
    /// What the place is of, to tell apart findings that are otherwise printed alike.
    #[serde(skip)]
    pub origin: Origin,
}

impl Location {
    /// Whether both are printed as the same place, whatever site or mutant they are of.
    pub(crate) fn same_place(&self, other: &Location) -> bool {
        (&self.file, self.line, self.column, &self.code)
            == (&other.file, other.line, other.column, &other.code)
    }

    /// What tells the finding here from others that are printed alike, `None` where it is
    /// not of a site.
    pub(crate) fn variant(&self) -> Option<String> {
        let Origin { site, mutant, .. } = &self.origin;
        (!site.is_empty()).then(|| variant_hash(&[site, mutant]))
    }
}

/// The site and mutant a [`Location`] stands for. Several can share a place and its
/// printed code: the values a body is replaced by, the two bounds of a `clamp`, and
/// expressions that start together and differ only past the point where code is cut.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Origin {
    /// The site: see [`site_variant`]. Empty where the place is not that of a site.
    pub site: String,
    /// The mutant, where each mutant of the site has a finding of its own. Empty for the
    /// first of them.
    pub mutant: String,
    pub end: SiteEnd,
    /// Each surviving mutant as it is shown and as 0.29.0 and earlier wrote it, where any
    /// of them is not written alike (see [`describe_within`]): what users accepted under
    /// the earlier wording is the same mutant.
    pub earlier: Vec<(String, String)>,
}

/// Where the code of a site ends in its file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SiteEnd {
    #[default]
    Unknown,
    /// At this byte offset.
    Offset(usize),
    /// This many bytes after its line and column. The range of a site that is a whole
    /// function is the inside of its body, while its place and code are the signature.
    Length(usize),
}

/// The name a finding keeps from run to run: its kind, its file, the item it is in, its
/// code, and which of the places with that code in that item it is (0 for the first).
/// Lines are not in it, so code that moves keeps its name, and neither are the words
/// that describe the surviving mutants, so those can be improved.
///
/// Several findings of one kind at one place share this name. All but the first of them
/// have [`finding_variant_id`]s.
pub fn finding_id(kind: &str, at: &Location, nth: usize) -> String {
    format!("{kind}|{}|{}|{}|{nth}", at.file, at.item, at.code)
}

/// The name of a finding that is not the first at its place: the shared name followed by
/// `~` and eight hexadecimal digits of a hash of what it is (`variant`).
pub fn finding_variant_id(base: &str, variant: &[&str]) -> String {
    format!("{base}~{}", variant_hash(variant))
}

fn variant_hash(variant: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for part in variant {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    let digest = hash.finalize();
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

/// The name a finding shares with the others at its place: `id` without what
/// [`finding_variant_id`] added. It is the whole `id` of the first of them, and the `id`
/// all of them had in 0.29.0 and earlier.
pub fn shared_finding_id(id: &str) -> &str {
    // The last part of a shared name is a number, so a `~` after the last `|` is not of
    // the code.
    let last = id.rfind('|').map_or(id.len(), |at| at + 1);
    match id[last..].split_once('~') {
        Some((nth, _)) if !nth.is_empty() && nth.bytes().all(|b| b.is_ascii_digit()) => {
            &id[..last + nth.len()]
        }
        _ => id,
    }
}

/// What tells a site from the others that start at the same place with the same printed
/// code: its kind, the value a body is replaced by, and the code where it was cut.
pub(crate) fn site_variant(site: &Site) -> String {
    let value = match &site.kind {
        SiteKind::Body { value, .. } => value.as_str(),
        _ => "",
    };
    let whole = one_line_within(&site.text, usize::MAX);
    // Most code is not cut, and is in the name already.
    let whole = if whole == one_line(&site.text) {
        ""
    } else {
        &whole
    };
    format!("{}|{value}|{whole}", site.kind.name())
}

/// Annotation for a finding that is likely equivalent (not auto-suppressed to avoid
/// false negatives), paired with a copy-pasteable `// tmt:ignore[...]` directive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LikelyEquivalent {
    pub reason: String,
    pub ignore_comment: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Finding {
    /// No test input can tell these mutants from the original.
    InputGap {
        #[serde(flatten)]
        at: Location,
        /// Source-level form of mutants that pass every test.
        survivors: Vec<String>,
        /// How many mutants the gap lets through in total. In JSON this is the number
        /// `survivor_count`, which stops at `u64::MAX`; a larger total is given in full
        /// by the string `survivor_count_exact` beside it (see [`SurvivorCountFields`]).
        #[serde(flatten, serialize_with = "serialize_survivor_count")]
        survivor_count: u128,
        /// Inputs to add, in words.
        add_tests: Vec<String>,
        /// What the tests did feed the comparison.
        observed: Option<String>,
        /// Tests that executed this site during tracing.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tests: Vec<String>,
        /// Whether the tests were re-run against a survivor to confirm.
        verified: bool,
        /// Present when the gap is statically likely to be equivalent.
        #[serde(skip_serializing_if = "Option::is_none")]
        likely_equivalent: Option<LikelyEquivalent>,
    },
    /// Tests execute the changed behaviour, and still pass.
    AssertionGap {
        #[serde(flatten)]
        at: Location,
        survivors: Vec<String>,
        /// Tests whose execution changed under the mutants but did not fail.
        tests: Vec<String>,
        /// What one surviving mutant changes later in those tests: the places an
        /// assertion could catch it. Empty when that was not looked into.
        effects: Vec<String>,
        /// The mutant whose effects those are, as it is written in `survivors`.
        effects_of: Option<String>,
        /// Why `effects` is empty although the mutant was followed.
        #[serde(skip_serializing_if = "Option::is_none")]
        effects_missing: Option<EffectsMissing>,
        #[serde(skip_serializing_if = "Option::is_none")]
        witness: Option<VerifiedWitness>,
        /// Present when the gap is statically likely to be equivalent.
        #[serde(skip_serializing_if = "Option::is_none")]
        likely_equivalent: Option<LikelyEquivalent>,
    },
    /// A mutant that was built on its own passes every test, and nothing was recorded
    /// that says why: whether no test runs the code (nothing can be recorded in a
    /// `const fn`), or one does and does not look at the result.
    Survivor {
        #[serde(flatten)]
        at: Location,
        survivors: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        witness: Option<VerifiedWitness>,
        /// Set when the mutant is a change undone (`--since`): the revision whose code
        /// was put back.
        #[serde(skip_serializing_if = "Option::is_none")]
        change_since: Option<String>,
        /// What to add, when the kind of mutant says it and nothing was verified.
        #[serde(skip_serializing_if = "Option::is_none")]
        advice: Option<String>,
        /// Present when the survivor is statically likely to be equivalent.
        #[serde(skip_serializing_if = "Option::is_none")]
        likely_equivalent: Option<LikelyEquivalent>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct VerifiedWitness {
    pub call: String,
    pub original: String,
    pub mutant: String,
    pub assertion: String,
    /// When the original and mutant returned the same multi-field struct differing on one
    /// field (recursively), the narrowed dotted field path (e.g. `"fee"` or `"inner.fee"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub individually_killed: Option<usize>,
    /// The test that makes the call, where the values are those the call has there:
    /// after what that test does before it. In a test of its own it may return another.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_test: Option<String>,
    /// The line of the finding's file on which that test makes the call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_test_line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_test_column: Option<usize>,
}

/// How a total number of survivors is written in JSON and SARIF.
///
/// A gap between two 64-bit values can let through more than `u64::MAX` mutants, and a
/// JSON number that large is neither accepted by `serde_json::Value` nor read back
/// exactly by most consumers. So the number stops at `u64::MAX`, its type never
/// changes, and only when it has stopped short is the exact total given as well, as a
/// decimal string: its presence says that the number is a lower bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurvivorCountFields {
    /// The total, or `u64::MAX` when the total is larger.
    pub number: u64,
    /// The total in decimal, present only when it is larger than `u64::MAX`.
    pub exact: Option<String>,
}

impl SurvivorCountFields {
    pub fn of(count: u128) -> Self {
        match u64::try_from(count) {
            Ok(number) => Self {
                number,
                exact: None,
            },
            Err(_) => Self {
                number: u64::MAX,
                exact: Some(count.to_string()),
            },
        }
    }

    /// Reads the total back from a finding in a JSON report: the exact string when
    /// there is one, else the number.
    pub fn read(finding: &serde_json::Value) -> Option<u128> {
        finding
            .get("survivor_count_exact")
            .and_then(serde_json::Value::as_str)
            .and_then(|text| text.parse::<u128>().ok())
            .or_else(|| {
                finding
                    .get("survivor_count")
                    .and_then(serde_json::Value::as_u64)
                    .map(u128::from)
            })
    }
}

fn serialize_survivor_count<S: serde::Serializer>(
    count: &u128,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap as _;
    let fields = SurvivorCountFields::of(*count);
    let mut map = serializer.serialize_map(Some(1 + usize::from(fields.exact.is_some())))?;
    map.serialize_entry("survivor_count", &fields.number)?;
    if let Some(exact) = &fields.exact {
        map.serialize_entry("survivor_count_exact", exact)?;
    }
    map.end()
}

impl Finding {
    pub fn at(&self) -> &Location {
        let (Finding::InputGap { at, .. }
        | Finding::AssertionGap { at, .. }
        | Finding::Survivor { at, .. }) = self;
        at
    }

    pub fn at_mut(&mut self) -> &mut Location {
        let (Finding::InputGap { at, .. }
        | Finding::AssertionGap { at, .. }
        | Finding::Survivor { at, .. }) = self;
        at
    }

    pub fn survivors(&self) -> &[String] {
        let (Finding::InputGap { survivors, .. }
        | Finding::AssertionGap { survivors, .. }
        | Finding::Survivor { survivors, .. }) = self;
        survivors
    }

    /// Whether `text` names a surviving mutant, as it is shown or as it was before.
    pub(crate) fn has_survivor(&self, text: &str) -> bool {
        (self.survivors().iter()).any(|shown| self.is_shown_as(shown, text))
    }

    /// Whether `text` names the mutant that is `shown`: it is how that is written now or was
    /// written before.
    pub(crate) fn is_shown_as(&self, shown: &str, text: &str) -> bool {
        let mut earlier = self.at().origin.earlier.iter();
        shown == text || earlier.any(|(now, was)| now == shown && was == text)
    }

    /// The surviving mutants in the wording of 0.29.0 and earlier.
    pub(crate) fn earlier_survivors(&self) -> Vec<String> {
        let earlier = &self.at().origin.earlier;
        if earlier.is_empty() {
            return self.survivors().to_vec();
        }
        let known = |shown: &String| self.survivors().contains(shown);
        (earlier.iter().filter(|(shown, _)| known(shown)))
            .map(|(_, was)| was.clone())
            .collect()
    }

    pub(crate) fn set_witness(&mut self, evidence: VerifiedWitness) {
        match self {
            Self::AssertionGap { witness, .. } | Self::Survivor { witness, .. } => {
                if witness.is_none() {
                    *witness = Some(evidence);
                }
            }
            Self::InputGap { .. } => {}
        }
    }

    /// The kind as the JSON report and the names of findings spell it.
    pub fn kind(&self) -> &'static str {
        match self {
            Finding::InputGap { .. } => "input_gap",
            Finding::AssertionGap { .. } => "assertion_gap",
            Finding::Survivor { .. } => "survivor",
        }
    }

    pub fn likely_equivalent(&self) -> Option<&LikelyEquivalent> {
        let (Finding::InputGap {
            likely_equivalent, ..
        }
        | Finding::AssertionGap {
            likely_equivalent, ..
        }
        | Finding::Survivor {
            likely_equivalent, ..
        }) = self;
        likely_equivalent.as_ref()
    }

    pub fn survivor_count(&self) -> u128 {
        match self {
            Finding::InputGap {
                survivor_count,
                survivors,
                ..
            } => (*survivor_count).max(survivors.len() as u128),
            Finding::AssertionGap { survivors, .. } | Finding::Survivor { survivors, .. } => {
                survivors.len() as u128
            }
        }
    }
}

/// What decides which code cargo compiles, as given on the command line.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct CargoConfig {
    pub features: Vec<String>,
    pub all_features: bool,
    pub no_default_features: bool,
    pub locked: bool,
}

/// What a run looked at and how: a report says nothing about what is outside of it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Nextest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Shard {
    pub index: usize,
    pub count: usize,
    pub round_robin: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Analysis {
    /// The package's directory in its git repository (`crates/core/`; empty at the top).
    pub package_path: String,
    /// Only the code changed since this revision.
    pub since: Option<String>,
    /// Skip unchanged-line weakened-test auditing under `--since`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_weakened_tests: bool,
    /// Configured weakened-test auditing mode when non-default (`changed-fns`, `all`, `off`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weakened_tests_mode: Option<&'static str>,
    /// Explicit `--max-weakened-mutants` cap, if configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_weakened_mutants: Option<usize>,
    /// Only these lines.
    pub lines: Vec<String>,
    /// Package-relative file glob patterns excluded from mutation.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_files: Vec<String>,
    /// The rules of `--rule`: all where it is empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
    /// The rules of `--exclude-rule`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_rules: Vec<String>,
    /// The packages whose tests were run.
    pub tests_of: Vec<String>,
    pub cargo: CargoConfig,
    pub opt_level: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_timeout_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_jobs: Option<usize>,
    pub timeout_recheck: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wrapper_grace_seconds: Option<u64>,
    /// Mutants that need a build of their own were run.
    pub rebuild: bool,
    /// Predicted survivors were re-run.
    pub verified: bool,
    pub doc_tests: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub source_only: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub literal_operators: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shard: Option<Shard>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nextest: Option<Nextest>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub error_values: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_selection: Option<TestSelection>,
    /// The test targets with a harness of their own (`harness = false`): each was run whole
    /// and without arguments.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub custom_harnesses: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub git_index: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub copy_fixtures: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub copy_fixture_excludes: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub output_fixtures: Vec<crate::output_fixture::Fixture>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stage_external: Vec<crate::driver::StageExternal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TestSelection {
    pub build_scope: TestBuildScope,
    pub wrapper: Option<String>,
    pub tests: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TestBuildScope {
    #[default]
    PackageWide,
    SelectedTargets,
}

fn serialize_path_lossy<S: serde::Serializer>(
    path: &std::path::Path,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.to_string_lossy())
}

/// Timing of one baseline runner that completed during the baseline stage.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BaselineTimingEntry {
    pub runner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
    pub elapsed_seconds: f64,
}

/// Structured diagnostic written when a baseline run exceeds its time budget.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BaselineTimeoutDiagnostic {
    pub schema_version: u32,
    pub package: String,
    pub stage: &'static str,
    pub runner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
    pub elapsed_seconds: f64,
    pub budget_seconds: u64,
    pub completed_baselines: usize,
    pub total_baselines: usize,
    pub partial_baseline: bool,
    #[serde(serialize_with = "serialize_path_lossy")]
    pub log: PathBuf,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rerun_args: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_args: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub completed_timings: Vec<BaselineTimingEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub log_summary: Vec<String>,
}

/// Structured diagnostic emitted when a baseline run fails on unmutated code.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BaselineFailureDiagnostic {
    pub schema_version: u32,
    pub package: String,
    pub stage: &'static str,
    pub runner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
    pub reason: &'static str,
    pub elapsed_seconds: f64,
    pub completed_baselines: usize,
    pub total_baselines: usize,
    #[serde(serialize_with = "serialize_path_lossy")]
    pub log: PathBuf,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub completed_timings: Vec<BaselineTimingEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub log_summary: Vec<String>,
}

/// Top-level JSON report emitted when `--format json` fails during the baseline stage.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BaselineErrorReport {
    pub schema_version: u32,
    pub package: String,
    pub evaluation: Evaluation,
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wrapper_grace_outcomes: Option<WrapperGraceOutcomes>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_timeout: Option<BaselineTimeoutDiagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_failure: Option<BaselineFailureDiagnostic>,
}

/// Unix timeout `--wrapper-grace` outcomes when `--test-wrapper` is configured.
///
/// Both counters are always serialized (including `0`) whenever `--test-wrapper` is
/// configured so callers can distinguish "no timeout used the grace period" from
/// older versions that did not record grace outcomes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WrapperGraceOutcomes {
    /// Wrapper processes observed to exit after SIGTERM before SIGKILL escalation.
    pub exited: usize,
    /// Wrapper processes still running when `--wrapper-grace` elapsed (escalated to SIGKILL).
    pub expired: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Evaluation {
    NoSites,
    NoMutantsExecuted,
    /// Evaluation was incomplete due to unbuilt or unevaluated mutants, skipped probes,
    /// unconfirmed timeouts, or incomplete weakened-test checks. Narrowing or capping
    /// can leave a partial evaluation even when no mutants ran.
    Partial,
    /// Baseline tests failed or timed out before mutation evaluation could begin.
    BaselineFailed,
}

/// Partition of [`Report::mutants_survived`] by what happened to each surviving mutant.
///
/// The fields are mutually exclusive and exhaustive:
/// `reported + suppressed + redundant_constant + preexisting_unchanged + unchanged_not_compared + unconfirmed_gap == mutants_survived`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SurvivorBreakdown {
    /// Surviving mutants emitted in [`Report::findings`] (after suppressions).
    /// Note that one finding can group multiple surviving mutants at the same site.
    pub reported: usize,
    /// Surviving mutants whose finding was suppressed by `// tmt:ignore` or `--baseline`.
    pub suppressed: usize,
    /// Surviving mutants omitted because an enclosing or sole expression was already
    /// classified as constant in the tests.
    pub redundant_constant: usize,
    /// Surviving mutants in unchanged code (reached by changed tests under `--since`)
    /// confirmed to have also survived the earlier tests, so they are not regressions.
    pub preexisting_unchanged: usize,
    /// Surviving mutants in unchanged code (under `--since`) whose status against the
    /// earlier tests could not be evaluated (earlier tests failed to build/pass or the
    /// mutant run was unable/unconfirmed).
    pub unchanged_not_compared: usize,
    /// Surviving confirmation mutants whose predicted gap was not confirmed
    /// (another confirmation mutant for the same gap was refuted or not evaluated).
    pub unconfirmed_gap: usize,
}

impl SurvivorBreakdown {
    /// Total surviving mutants accounted for across all categories, returning `None` on overflow.
    pub fn checked_total(&self) -> Option<usize> {
        self.reported
            .checked_add(self.suppressed)?
            .checked_add(self.redundant_constant)?
            .checked_add(self.preexisting_unchanged)?
            .checked_add(self.unchanged_not_compared)?
            .checked_add(self.unconfirmed_gap)
    }

    /// Total surviving mutants accounted for across all categories.
    pub fn total(&self) -> usize {
        self.reported
            + self.suppressed
            + self.redundant_constant
            + self.preexisting_unchanged
            + self.unchanged_not_compared
            + self.unconfirmed_gap
    }

    /// Surviving mutants intentionally not emitted as findings (excluding suppressions).
    pub fn unreported(&self) -> usize {
        self.redundant_constant
            + self.preexisting_unchanged
            + self.unchanged_not_compared
            + self.unconfirmed_gap
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TimeoutRechecks {
    pub first_pass: usize,
    pub confirmed: usize,
    pub recovered: usize,
    pub unconfirmed: usize,
}

impl TimeoutRechecks {
    fn is_empty(&self) -> bool {
        self.first_pass == 0
    }
}

/// Why nothing is known of what a surviving mutant changes in the tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectsMissing {
    /// The phase budget was exhausted before this trace started.
    Budget,
    /// The tests ran out of time while they were recorded.
    Timeout,
    /// A test failed while it was recorded, though it passes otherwise.
    TestFailed,
    /// The test program gave up, or could not run as this mutant.
    Unable,
    /// The tests passed, but their record is missing, empty or cut short.
    IncompleteTrace,
}

impl EffectsMissing {
    pub const ALL: [EffectsMissing; 5] = [
        Self::Budget,
        Self::Timeout,
        Self::TestFailed,
        Self::Unable,
        Self::IncompleteTrace,
    ];

    /// The reason as JSON spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Budget => "budget",
            Self::Timeout => "timeout",
            Self::TestFailed => "test_failed",
            Self::Unable => "unable",
            Self::IncompleteTrace => "incomplete_trace",
        }
    }

    /// The reason in words, for the text formats.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Budget => "the effect tracing budget was exhausted",
            Self::Timeout => {
                "the tests timed out while they were recorded (a longer `--timeout` may help)"
            }
            Self::TestFailed => "a test failed while it was recorded, though it passes otherwise",
            Self::Unable => "the tests could not be run while recording",
            Self::IncompleteTrace => "the record of the tests is empty or incomplete",
        }
    }
}

/// Optional breakdown within the mutant stage, in wall-clock seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct MutantsTimings {
    pub first_pass_seconds: f64,
    pub recheck_seconds: f64,
    pub premeasure_seconds: f64,
}

/// How long each phase of a run took, by the clock. A phase that did not run took 0, and
/// the phases add up to `total_seconds`. Rounded to milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Timings {
    /// Reading the package, copying the workspace and finding the sites.
    pub setup_seconds: f64,
    /// Building the instrumented tests, again where a probe did not compile.
    pub build_seconds: f64,
    /// Running the unchanged tests, with and without recording.
    pub baseline_seconds: f64,
    /// Planning and running the mutants that are switched on in the built tests, with
    /// their timeout rechecks and the checks for weakened tests.
    pub mutants_seconds: f64,
    /// Already included in `mutants_seconds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutants_detail: Option<MutantsTimings>,
    /// The checks of `--audit` that need no build.
    pub audit_seconds: f64,
    /// Following the surviving mutants through the tests.
    pub effects_seconds: f64,
    /// Building and running mutants of the source.
    pub source_mutants_seconds: f64,
    /// Undoing the changes since `--since`, one by one.
    pub changes_seconds: f64,
    /// Looking for tests that tell a survivor from the original.
    pub witnesses_seconds: f64,
    /// Naming, suppressing and recording the findings.
    pub report_seconds: f64,
    pub total_seconds: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    ProbeCompileError,
    ProbeReplacedBySourceRebuild,
    RequiresSourceRebuild,
    /// This build does not compile the code: it is under a `cfg` that is off, or in a file
    /// that no built target reads. In the default mode it is neither in `unreached` nor
    /// among the mutants that `--rebuild` runs.
    SourceNotBuilt,
    UnparseableSource,
    /// Under `--since`: a changed file (or submodule) that no analysis accounts for.
    /// Always counted in `mutants_not_evaluated`.
    ChangeNotEvaluated,
}

impl SkipReason {
    /// Every reason, in declaration order.
    pub const ALL: [SkipReason; 6] = [
        SkipReason::ProbeCompileError,
        SkipReason::ProbeReplacedBySourceRebuild,
        SkipReason::RequiresSourceRebuild,
        SkipReason::SourceNotBuilt,
        SkipReason::UnparseableSource,
        SkipReason::ChangeNotEvaluated,
    ];

    /// The reason as JSON spells it (`requires_source_rebuild`), for the other formats.
    pub fn as_str(self) -> &'static str {
        match self {
            SkipReason::ProbeCompileError => "probe_compile_error",
            SkipReason::ProbeReplacedBySourceRebuild => "probe_replaced_by_source_rebuild",
            SkipReason::RequiresSourceRebuild => "requires_source_rebuild",
            SkipReason::SourceNotBuilt => "source_not_built",
            SkipReason::UnparseableSource => "unparseable_source",
            SkipReason::ChangeNotEvaluated => "change_not_evaluated",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SkippedSite {
    #[serde(flatten)]
    pub at: Location,
    pub end_line: usize,
    pub end_column: usize,
    pub reason: SkipReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

impl SkippedSite {
    pub(crate) fn new(
        at: Location,
        (end_line, end_column): (usize, usize),
        reason: SkipReason,
        diagnostic: Option<String>,
    ) -> Self {
        Self {
            at,
            end_line,
            end_column,
            reason,
            diagnostic,
        }
    }
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

/// What a run that was asked to check itself found (`--audit`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Audit {
    /// Surviving mutants that were run once more, against every test of every binary.
    pub sampled: usize,
    /// How many surviving mutants there were to choose from.
    pub survivors: usize,
    /// Sampled survivors whose all-tests re-run could not be judged (`Unable` or unconfirmed timeout).
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub not_audited: usize,
    /// Where one of those failed a test it had not been run against: the tests were not
    /// chosen as they should have been, or do not always do the same.
    pub disagreements: Vec<Location>,
    /// Test binaries whose second recorded run was not like the first, with the number
    /// of records (what one test saw at one site) that differ.
    pub trace_differences: Vec<TraceDifference>,
    /// True when the second trace recording pass did not finish (e.g. interrupted).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trace_rerun_incomplete: bool,
    /// Mutants that were run as probes and chosen to be built from the source as well.
    pub rebuilt: usize,
    /// Of those, the ones that built and whose two results could be compared.
    pub compared: usize,
    /// And the ones that did not build (or whose probe run could not be evaluated):
    /// nothing is known about them.
    pub not_compared: usize,
    /// Where the two did not agree on whether the tests pass.
    pub source_disagreements: Vec<SourceDisagreement>,
}

/// A mutant on which its probe and its source form do not agree.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SourceDisagreement {
    #[serde(flatten)]
    pub at: Location,
    pub mutant: String,
    /// `passes` or `fails`: what the tests did with the probe, and with the source.
    pub as_probe: String,
    pub built: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TraceDifference {
    pub binary: String,
    pub records: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub rerun_failed: bool,
}

/// A source edit in the candidate catalogue. Byte offsets refer to the original file.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CandidateEdit {
    pub file: String,
    pub line: usize,
    pub column: usize,
    pub start: usize,
    pub end: usize,
    pub before: String,
    pub replacement: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UnviableEdit {
    #[serde(flatten)]
    pub edit: CandidateEdit,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Candidate {
    /// The name of the change for `--rule` and `--exclude-rule`.
    pub rule: &'static str,
    pub what: String,
    pub into: String,
    pub requires_rebuild: bool,
    pub edits: Vec<CandidateEdit>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Machine-readable summary of the analysis capabilities active for a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    pub tool_version: String,
    pub test_tool: String,
    pub operand_recording: bool,
    pub threshold_synthesis: bool,
    pub reachability: bool,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            test_tool: "cargo".to_string(),
            operand_recording: true,
            threshold_synthesis: true,
            reachability: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Gate {
    /// Whether an open gap fails the run (`--fail-on-gaps`, `--no-fail-on-gaps`).
    pub fail_on_gaps: bool,
    pub ignore_likely_equivalent: bool,
    pub actionable_findings: usize,
    pub ignored_likely_equivalent: usize,
    pub exit_code: u8,
    pub reason: &'static str,
}

/// What a run is asked to fail on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GatePolicy {
    /// Exit with 2 while a gap is open.
    pub fail_on_gaps: bool,
    /// Gaps that are [`Report::is_likely_equivalent_ignorable`] do not fail the run.
    pub ignore_likely_equivalent: bool,
}

impl Default for GatePolicy {
    fn default() -> Self {
        Self {
            fail_on_gaps: true,
            ignore_likely_equivalent: false,
        }
    }
}

/// Reason weakened-test comparison against the tests at `--since` was skipped or failed baseline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WeakenedSkipReason {
    /// Disabled via `--no-weakened-tests` or `weakened_tests = false`.
    Disabled,
    /// `--source-only` mode cannot evaluate unchanged-line weakened tests without per-site rebuilds.
    SourceOnly,
    /// Earlier tests failed to compile or failed on current code while production changes were present.
    IncompatiblePreviousTests,
    /// Earlier tests built, but no earlier test matched the active narrowing test filter (e.g. `--include-test` on a newly added test).
    NoMatchingPreviousTests,
    /// Earlier tests failed to compile or pass even though no production changes occurred since `--since`.
    PreviousTestsFailed,
    /// Earlier tests timed out on current unmutated code.
    PreviousTestsTimedOut,
    /// Earlier tests could not be judged (`Unable`) on current unmutated code.
    PreviousTestsUnable,
    /// Unchanged-line weakened-test checks were capped at a mutant limit (`auto` default or `--max-weakened-mutants`).
    Capped,
}

impl WeakenedSkipReason {
    /// True when the earlier tests failed, timed out, or were unable without an incompatible
    /// production-code excuse, requiring an incomplete exit status (`3`).
    pub fn is_baseline_failure(self) -> bool {
        matches!(
            self,
            Self::PreviousTestsFailed | Self::PreviousTestsTimedOut | Self::PreviousTestsUnable
        )
    }
}

/// Breakdown of unchanged-line (`beyond`) weakened-test checks performed under `--since`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WeakenedChecks {
    /// Unchanged-line (`beyond`) sites included for weakened-test auditing.
    pub sites: usize,
    /// Unchanged-line (`beyond`) mutants executed against current tests.
    pub evaluated: usize,
    /// Unchanged-line (`beyond`) mutants killed by current tests.
    pub killed: usize,
    /// Unsuppressed weakened-test findings emitted in [`Report::findings`].
    pub weakened: usize,
    /// Weakened-test findings suppressed by `// tmt:ignore` or `--baseline`.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub suppressed: usize,
    /// Executed unchanged-line mutants whose current-test verdict was `Unable` or unconfirmed timeout.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub incomplete: usize,
    /// Surviving unchanged-line mutants interrupted before comparison against earlier tests completed.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub pending_comparison: usize,
    /// Planned unchanged-line mutants not executed (interrupted or skipped after precheck).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub not_evaluated: usize,
    /// Reason comparison against earlier tests was skipped or failed baseline, if applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<WeakenedSkipReason>,
    /// True when unchanged-line weakened-test checks were narrowed to sites reached by changed test functions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub narrowed_to_changed_fns: bool,
    /// Unchanged-line (`beyond`) sites excluded by `--weakened-tests=changed-fns` narrowing.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub narrowed_out_sites: usize,
    /// Unchanged-line (`beyond`) mutants excluded by `--weakened-tests=changed-fns` narrowing.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub narrowed_out_mutants: usize,
}

impl WeakenedChecks {
    /// True when weakened-test auditing left candidates uncompared or failed earlier-test checks
    /// (excluding explicit user opt-outs `--no-weakened-tests` and `--source-only`).
    pub fn is_incomplete(&self) -> bool {
        let opted_out = matches!(
            self.skipped_reason,
            Some(WeakenedSkipReason::Disabled | WeakenedSkipReason::SourceOnly)
        );
        self.incomplete > 0
            || self.pending_comparison > 0
            || self.narrowed_to_changed_fns
            || (self.not_evaluated > 0 && !opted_out)
            || matches!(
                self.skipped_reason,
                Some(
                    WeakenedSkipReason::IncompatiblePreviousTests
                        | WeakenedSkipReason::NoMatchingPreviousTests
                        | WeakenedSkipReason::PreviousTestsFailed
                        | WeakenedSkipReason::PreviousTestsTimedOut
                        | WeakenedSkipReason::PreviousTestsUnable
                        | WeakenedSkipReason::Capped
                )
            )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub capabilities: Capabilities,
    pub package: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mutants: Option<Vec<Candidate>>,
    pub analysis: Analysis,
    /// Present when the run was asked to check itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit: Option<Audit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evaluation: Option<Evaluation>,
    /// Policy and exit verdict applied by the CLI gate when rendering this report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<Gate>,
    /// True when the run was stopped early by `SIGINT` or `SIGTERM` and only
    /// already-completed outcomes are included.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
    pub sites: usize,
    /// Sites that could not be instrumented (the probe did not compile there).
    pub skipped_sites: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedSite>,
    /// Values a function's body was to be replaced by that do not have its type
    /// (`Default::default()` for a type without a default): those mutants do not exist.
    pub unviable_mutants: usize,
    /// Individual source edits rejected by the compiler, including cached refusals.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unviable_edits: Vec<UnviableEdit>,
    /// Mutants that need a build of their own and were not asked for (`--rebuild`).
    pub mutants_not_built: usize,
    /// Mutants that could not be run as what they are (a range that ends at the largest
    /// value of its type cannot be made to include it): neither killed nor survivors.
    pub mutants_not_evaluated: usize,
    /// Of those, the mutants of code that is not part of this build (another target's
    /// file, or a `cfg` the features turn off).
    pub mutants_not_compiled: usize,
    /// Builds of a mutant, a change undone (`--since`) or a witness that ended without
    /// the compiler judging the code: stopped at their time limit, killed, failed in
    /// cargo, or answered with a binary of other source even after the retry. Their
    /// mutants are among `mutants_not_evaluated`, and the run cannot pass.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed_builds: usize,
    /// Unresolved external SIGKILLs after retries or source replacements, including witness checks.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub external_sigkills: usize,
    pub mutants_run: usize,
    pub mutants_killed: usize,
    /// Killed mutants that were stopped by the timeout (typically an endless loop).
    /// This is a subset of `mutants_killed`.
    pub mutants_timed_out: usize,
    /// Evaluated mutants that passed the tests (`mutants_run - mutants_killed`).
    pub mutants_survived: usize,
    /// Complete accounting of `mutants_survived` by disposition.
    pub survivor_breakdown: SurvivorBreakdown,
    #[serde(skip_serializing_if = "TimeoutRechecks::is_empty")]
    pub timeout_rechecks: TimeoutRechecks,
    /// Unix `--wrapper-grace` timeout outcomes when `--test-wrapper` is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wrapper_grace_outcomes: Option<WrapperGraceOutcomes>,
    pub findings: Vec<Finding>,
    /// Findings left out because of a `// tmt:ignore` comment or the baseline.
    pub suppressed: usize,
    /// Number of candidate outcomes reused from a `--checkpoint` file during this run.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub checkpoint_reused: usize,
    /// Path to the baseline file applied during this run, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<PathBuf>,
    /// Integration test files changed since `--since` whose weakening was not evaluated
    /// because `--since` scopes mutations to changed production files.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unassessed_test_changes: Vec<String>,
    /// Code no test executes.
    pub unreached: Vec<Location>,
    /// Files where every instrumented site was unreached by tests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreached_files: Vec<String>,
    /// Survivors predicted from the trace that a re-run killed: the tests are not deterministic.
    pub unstable: Vec<Location>,
    /// Findings in code that did not change, of a file whose tests did (`--since`): the
    /// tests as they were at the revision found these mutants out.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub weakened: Vec<Location>,
    /// Accounting of unchanged-line (`beyond`) weakened-test checks under `--since`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weakened_checks: Option<WeakenedChecks>,
    /// How long the phases of the run took. Absent for `--list` and where nothing ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timings: Option<Timings>,
}

/// Whether a weakened-test location names the finding at `at`: the same place, and the
/// same code and id where both are known.
fn weakened_location_matches(before: &Location, at: &Location) -> bool {
    (before.file.as_str(), before.line, before.column) == (at.file.as_str(), at.line, at.column)
        && (before.code.is_empty() || at.code.is_empty() || before.code == at.code)
        && (before.id.is_empty() || at.id.is_empty() || before.id == at.id)
}

impl Default for Report {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            capabilities: Capabilities::default(),
            package: String::new(),
            mutants: None,
            analysis: Analysis::default(),
            audit: None,
            evaluation: None,
            gate: None,
            interrupted: false,
            sites: 0,
            skipped_sites: 0,
            skipped: Vec::new(),
            unviable_mutants: 0,
            unviable_edits: Vec::new(),
            mutants_not_built: 0,
            mutants_not_evaluated: 0,
            mutants_not_compiled: 0,
            failed_builds: 0,
            external_sigkills: 0,
            mutants_run: 0,
            mutants_killed: 0,
            mutants_timed_out: 0,
            mutants_survived: 0,
            survivor_breakdown: SurvivorBreakdown::default(),
            timeout_rechecks: TimeoutRechecks::default(),
            wrapper_grace_outcomes: None,
            findings: Vec::new(),
            suppressed: 0,
            checkpoint_reused: 0,
            baseline: None,
            unassessed_test_changes: Vec::new(),
            unreached: Vec::new(),
            unreached_files: Vec::new(),
            unstable: Vec::new(),
            weakened: Vec::new(),
            weakened_checks: None,
            timings: None,
        }
    }
}

impl Report {
    /// Whether this report is incomplete (`Partial` or `NoMutantsExecuted`), meaning
    /// existing baseline entries must not be pruned as resolved.
    pub(crate) fn is_incomplete_evaluation(&self) -> bool {
        matches!(
            self.compute_evaluation(),
            Some(Evaluation::Partial | Evaluation::NoMutantsExecuted)
        )
    }

    fn compute_evaluation(&self) -> Option<Evaluation> {
        let weakened_incomplete = self
            .weakened_checks
            .as_ref()
            .is_some_and(WeakenedChecks::is_incomplete);
        if self.mutants_run == 0 {
            let weakened_baseline_failed = self
                .weakened_checks
                .as_ref()
                .and_then(|wc| wc.skipped_reason)
                .is_some_and(WeakenedSkipReason::is_baseline_failure);
            let weakened_narrowed = self
                .weakened_checks
                .as_ref()
                .is_some_and(|wc| wc.narrowed_to_changed_fns);
            let scoped_sites = self
                .weakened_checks
                .as_ref()
                .map_or(self.sites, |wc| self.sites.saturating_sub(wc.sites));
            let nothing_left = !self.interrupted
                && !weakened_baseline_failed
                && self.skipped.is_empty()
                && self.mutants_not_built == 0
                && self.mutants_not_evaluated == 0
                && self.failed_builds == 0
                && self.external_sigkills == 0;
            // The probes judged all there is, and every gap they found is accepted: this
            // is a whole run, unlike one whose tests reached nothing.
            if nothing_left
                && !weakened_incomplete
                && self.sites > 0
                && self.suppressed > 0
                && self.findings.is_empty()
                && self.unreached.is_empty()
            {
                return None;
            }
            let nothing_to_run =
                nothing_left && (self.sites == 0 || (weakened_narrowed && scoped_sites == 0));
            return Some(if !nothing_to_run {
                Evaluation::NoMutantsExecuted
            } else if weakened_incomplete {
                Evaluation::Partial
            } else {
                Evaluation::NoSites
            });
        }
        let incomplete = self.interrupted
            || self.mutants_not_built > 0
            || self.mutants_not_evaluated > 0
            // Not always among those: an audit twin or an existing witness whose build
            // failed has no mutant of its own there.
            || self.failed_builds > 0
            || self.external_sigkills > 0
            || self.skipped_sites > 0
            || self.timeout_rechecks.unconfirmed > 0
            || self.survivor_breakdown.unchanged_not_compared > 0
            || weakened_incomplete
            || (self.analysis.source_only && self.mutants_timed_out > 0)
            || self.has_unsettled_results()
            || self.skipped.iter().any(|entry| {
                matches!(
                    entry.reason,
                    SkipReason::UnparseableSource | SkipReason::ChangeNotEvaluated
                )
            });
        incomplete.then_some(Evaluation::Partial)
    }

    /// The code that this build leaves out (`source_not_built`), by file: how many places
    /// of each, the files with the most first.
    fn left_out_by_file(&self) -> Vec<(&str, usize)> {
        let mut by_file: std::collections::BTreeMap<&str, usize> = Default::default();
        for entry in &self.skipped {
            if entry.reason == SkipReason::SourceNotBuilt {
                *by_file.entry(&entry.at.file).or_default() += 1;
            }
        }
        let mut by_file: Vec<_> = by_file.into_iter().collect();
        by_file.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
        by_file
    }

    /// Under `--since`, the changed files that no analysis accounts for.
    pub fn unevaluated_changes(&self) -> impl Iterator<Item = &SkippedSite> {
        self.skipped
            .iter()
            .filter(|entry| entry.reason == SkipReason::ChangeNotEvaluated)
    }

    pub fn record_evaluation(&mut self) {
        self.evaluation = self.compute_evaluation();
    }

    /// Whether the mutant counts are internally consistent:
    /// - `mutants_run == mutants_killed + mutants_survived`
    /// - `mutants_timed_out <= mutants_killed`
    /// - `mutants_survived == survivor_breakdown.checked_total()`
    /// - `weakened_checks` sub-counts reconcile with scoped and surviving mutant counts
    /// - `weakened` has one entry per unsuppressed weakened finding (`weakened_checks.weakened`)
    pub fn counts_reconcile(&self) -> bool {
        let wc_ok = self.weakened_checks.as_ref().is_none_or(|wc| {
            let Some(scoped_run) = self.mutants_run.checked_sub(wc.evaluated) else {
                return false;
            };
            let Some(scoped_killed) = self.mutants_killed.checked_sub(wc.killed) else {
                return false;
            };
            let Some(beyond_survived) = wc.evaluated.checked_sub(wc.killed) else {
                return false;
            };
            let Some(weakened_findings_total) = wc.weakened.checked_add(wc.suppressed) else {
                return false;
            };
            let Some(accounted_beyond_survived) = weakened_findings_total
                .checked_add(self.survivor_breakdown.preexisting_unchanged)
                .and_then(|n| {
                    n.checked_add(
                        self.survivor_breakdown
                            .unchanged_not_compared
                            .max(wc.pending_comparison),
                    )
                })
            else {
                return false;
            };
            let zero_sites_clean = wc.sites > 0
                || (wc.evaluated == 0
                    && wc.killed == 0
                    && wc.weakened == 0
                    && wc.suppressed == 0
                    && wc.incomplete == 0
                    && wc.pending_comparison == 0
                    && wc.not_evaluated == 0);
            let interrupted_not_eval_ok = !self.interrupted
                || wc.skipped_reason.is_some()
                || wc
                    .incomplete
                    .checked_add(wc.not_evaluated)
                    .is_some_and(|n| n <= self.mutants_not_evaluated);
            wc.sites <= self.sites
                && zero_sites_clean
                && ((wc.narrowed_out_sites == 0 && wc.narrowed_out_mutants == 0)
                    || wc.narrowed_to_changed_fns)
                && scoped_killed <= scoped_run
                && wc.incomplete <= self.mutants_not_evaluated
                && interrupted_not_eval_ok
                && accounted_beyond_survived <= beyond_survived
                && wc.weakened <= self.findings.len()
                && wc.suppressed <= self.suppressed
                // `weakened` lists the weakened findings that are still reported: one entry
                // per finding, none for a finding that was suppressed.
                && self.weakened.len() == wc.weakened
                && self.weakened.iter().all(|before| {
                    self.findings
                        .iter()
                        .any(|finding| weakened_location_matches(before, finding.at()))
                })
        });
        self.mutants_killed.checked_add(self.mutants_survived) == Some(self.mutants_run)
            && self.mutants_timed_out <= self.mutants_killed
            && self.survivor_breakdown.checked_total() == Some(self.mutants_survived)
            && wc_ok
    }

    /// Puts the findings in reading order. Sites are numbered as they are discovered, and
    /// a statement is discovered before the expressions of the statements above it.
    pub fn sort_findings(&mut self) {
        self.findings.sort_by(|a, b| {
            let (a, b) = (a.at(), b.at());
            (&a.file, a.line, a.column).cmp(&(&b.file, b.line, b.column))
        });
    }

    /// Whether `at` matches a weakened-test location from `--since`.
    pub fn is_weakened(&self, at: &Location) -> bool {
        self.weakened
            .iter()
            .any(|before| weakened_location_matches(before, at))
    }

    /// Number of findings annotated as statically `likely_equivalent`.
    pub fn likely_equivalent_count(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| f.likely_equivalent().is_some())
            .count()
    }

    /// Whether a finding may be excluded from the exit-code gate under
    /// `--ignore-likely-equivalent`. Weakened tests and bundled multi-edit findings
    /// are never ignorable.
    pub fn is_likely_equivalent_ignorable(&self, finding: &Finding) -> bool {
        finding.likely_equivalent().is_some()
            && !self.is_weakened(finding.at())
            && finding.survivor_count() <= 1
    }

    /// Whether the run found something to act on: a gap, an unstable prediction, or an
    /// audit discrepancy (which means the report cannot be trusted as it stands).
    pub fn has_gaps(&self) -> bool {
        self.has_gaps_with_options(false)
    }

    /// Like [`Report::has_gaps`], optionally excluding single-edit non-weakened
    /// `likely_equivalent` findings from the exit-code gate.
    pub fn has_gaps_with_options(&self, ignore_likely_equivalent: bool) -> bool {
        self.has_open_gaps(ignore_likely_equivalent) || self.has_unsettled_results()
    }

    /// Whether a gap is left that is not suppressed: what the gap gate looks at.
    pub fn has_open_gaps(&self, ignore_likely_equivalent: bool) -> bool {
        self.findings
            .iter()
            .any(|f| !(ignore_likely_equivalent && self.is_likely_equivalent_ignorable(f)))
    }

    /// Conflicting verdicts and unresolved external kills prevent a settled evaluation.
    pub fn has_unsettled_results(&self) -> bool {
        self.external_sigkills > 0
            || !self.unstable.is_empty()
            || self.audit.as_ref().is_some_and(|audit| {
                !audit.disagreements.is_empty()
                    || !audit.source_disagreements.is_empty()
                    || !audit.trace_differences.is_empty()
            })
    }

    /// Records the CLI gate decision on this report so JSON consumers can reproduce
    /// why the run exited with `exit_code`.
    pub fn record_gate(&mut self, policy: GatePolicy, exit_code: u8, reason: &'static str) {
        let ignore_likely_equivalent = policy.ignore_likely_equivalent;
        let ignored_likely_equivalent = if ignore_likely_equivalent {
            self.findings
                .iter()
                .filter(|f| self.is_likely_equivalent_ignorable(f))
                .count()
        } else {
            0
        };
        let actionable_findings = self
            .findings
            .len()
            .saturating_sub(ignored_likely_equivalent);
        self.gate = Some(Gate {
            fail_on_gaps: policy.fail_on_gaps,
            ignore_likely_equivalent,
            actionable_findings,
            ignored_likely_equivalent,
            exit_code,
            reason,
        });
    }
}

pub fn location(file: &str, site: &Site) -> Location {
    Location {
        file: file.to_string(),
        line: site.line,
        column: site.column,
        code: one_line(&site.text),
        origin: Origin {
            site: site_variant(site),
            mutant: String::new(),
            end: match site.kind {
                SiteKind::Body { .. } | SiteKind::Return { .. } => SiteEnd::Length(site.text.len()),
                // It is at its operator, `&&` or `||`: there can be several in a chain.
                SiteKind::Logic { .. } => SiteEnd::Length(2),
                _ => SiteEnd::Offset(site.end),
            },
            earlier: vec![],
        },
        ..Location::default()
    }
}

/// A revision as a reader wants it: a full object name cut to its first twelve digits.
pub(crate) fn short_revision(revision: &str) -> &str {
    let full = revision.len() >= 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit());
    if full { &revision[..12] } else { revision }
}

/// Collapses runs of whitespace outside Rust string/char literals into single spaces
/// while preserving horizontal whitespace inside string, byte-string, C-string, raw-string,
/// and char/byte-char literals, and truncates at 100 characters with `"..."`.
pub(crate) fn one_line(code: &str) -> String {
    one_line_within(code, 100)
}

/// What [`one_line`] ends code with that it cut.
const ELLIPSIS: &str = "...";

/// Whether `text` holds code that [`one_line`] may have cut.
pub(crate) fn is_cut(text: &str) -> bool {
    text.contains(ELLIPSIS)
}

/// [`one_line`] with another limit on the number of characters.
fn one_line_within(code: &str, limit: usize) -> String {
    let prefix = limit - ELLIPSIS.len();

    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut output = String::with_capacity(code.len().min(limit.saturating_add(4)));
    let mut width = 0usize;
    let mut shortened_at = 0usize;
    let mut separated = false;

    let push_ch = |ch: char, out: &mut String, w: &mut usize, short_at: &mut usize| -> bool {
        if *w == limit {
            out.truncate(*short_at);
            out.push_str(ELLIPSIS);
            return false;
        }
        out.push(ch);
        *w += 1;
        if *w == prefix {
            *short_at = out.len();
        }
        true
    };

    // Injective single-line encoding for raw newlines inside literals:
    // preserves backslashes verbatim so `r"a\nb"` and `r"a<LF>b"` never collide.
    let push_lit_ch = |ch: char, out: &mut String, w: &mut usize, short_at: &mut usize| -> bool {
        match ch {
            '\n' => push_ch('↵', out, w, short_at) && push_ch('n', out, w, short_at),
            '\r' => push_ch('↵', out, w, short_at) && push_ch('r', out, w, short_at),
            '↵' => push_ch('↵', out, w, short_at) && push_ch('↵', out, w, short_at),
            other => push_ch(other, out, w, short_at),
        }
    };

    let mut i = 0usize;
    while i < len {
        // Line comment `// ...`: collapse whitespace inside comments without interpreting quotes.
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                let ch = code[i..].chars().next().unwrap();
                let ch_len = ch.len_utf8();
                i += ch_len;
                if ch.is_whitespace() {
                    separated = width != 0;
                    continue;
                }
                if separated {
                    if !push_ch(' ', &mut output, &mut width, &mut shortened_at) {
                        return output;
                    }
                    separated = false;
                }
                if !push_ch(ch, &mut output, &mut width, &mut shortened_at) {
                    return output;
                }
            }
            continue;
        }

        // Nested block comment `/* ... */`: collapse whitespace without interpreting quotes.
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            if separated {
                if !push_ch(' ', &mut output, &mut width, &mut shortened_at) {
                    return output;
                }
                separated = false;
            }
            if !push_ch('/', &mut output, &mut width, &mut shortened_at)
                || !push_ch('*', &mut output, &mut width, &mut shortened_at)
            {
                return output;
            }
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    if separated {
                        if !push_ch(' ', &mut output, &mut width, &mut shortened_at) {
                            return output;
                        }
                        separated = false;
                    }
                    if !push_ch('/', &mut output, &mut width, &mut shortened_at)
                        || !push_ch('*', &mut output, &mut width, &mut shortened_at)
                    {
                        return output;
                    }
                    i += 2;
                    depth += 1;
                    continue;
                }
                if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    if separated {
                        if !push_ch(' ', &mut output, &mut width, &mut shortened_at) {
                            return output;
                        }
                        separated = false;
                    }
                    if !push_ch('*', &mut output, &mut width, &mut shortened_at)
                        || !push_ch('/', &mut output, &mut width, &mut shortened_at)
                    {
                        return output;
                    }
                    i += 2;
                    depth -= 1;
                    continue;
                }
                let ch = code[i..].chars().next().unwrap();
                let ch_len = ch.len_utf8();
                i += ch_len;
                if ch.is_whitespace() {
                    separated = width != 0;
                    continue;
                }
                if separated {
                    if !push_ch(' ', &mut output, &mut width, &mut shortened_at) {
                        return output;
                    }
                    separated = false;
                }
                if !push_ch(ch, &mut output, &mut width, &mut shortened_at) {
                    return output;
                }
            }
            continue;
        }

        // Detect raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#.
        if bytes[i] == b'r' {
            let prev_is_ident = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')
                && !((bytes[i - 1] == b'b' || bytes[i - 1] == b'c')
                    && (i == 1 || !(bytes[i - 2].is_ascii_alphanumeric() || bytes[i - 2] == b'_')));
            if !prev_is_ident {
                let mut j = i + 1;
                while j < len && bytes[j] == b'#' {
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    let hashes = j - (i + 1);
                    if separated {
                        if !push_ch(' ', &mut output, &mut width, &mut shortened_at) {
                            return output;
                        }
                        separated = false;
                    }
                    // Emit `r` + hashes + opening `"`.
                    for ch in code[i..=j].chars() {
                        if !push_ch(ch, &mut output, &mut width, &mut shortened_at) {
                            return output;
                        }
                    }
                    i = j + 1;
                    // Copy raw string body until closing `"` + `hashes` `#`s.
                    while i < len {
                        let ch = code[i..].chars().next().unwrap();
                        let ch_len = ch.len_utf8();
                        if !push_lit_ch(ch, &mut output, &mut width, &mut shortened_at) {
                            return output;
                        }
                        i += ch_len;
                        if ch == '"' {
                            let mut h = 0usize;
                            while h < hashes && i + h < len && bytes[i + h] == b'#' {
                                h += 1;
                            }
                            if h == hashes {
                                for _ in 0..hashes {
                                    if !push_ch('#', &mut output, &mut width, &mut shortened_at) {
                                        return output;
                                    }
                                }
                                i += hashes;
                                break;
                            }
                        }
                    }
                    continue;
                }
            }
        }

        // Detect regular/byte/C string literal starting at `"`.
        if bytes[i] == b'"' {
            if separated {
                if !push_ch(' ', &mut output, &mut width, &mut shortened_at) {
                    return output;
                }
                separated = false;
            }
            if !push_ch('"', &mut output, &mut width, &mut shortened_at) {
                return output;
            }
            i += 1;
            let mut escaped = false;
            while i < len {
                let ch = code[i..].chars().next().unwrap();
                let ch_len = ch.len_utf8();
                if !push_lit_ch(ch, &mut output, &mut width, &mut shortened_at) {
                    return output;
                }
                i += ch_len;
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    break;
                }
            }
            continue;
        }

        // Detect char / byte-char literal `'x'` or `'\...'` without mistaking lifetimes like `'a`.
        if bytes[i] == b'\''
            && let Some(end_quote) = char_literal_end(code, i)
        {
            if separated {
                if !push_ch(' ', &mut output, &mut width, &mut shortened_at) {
                    return output;
                }
                separated = false;
            }
            for ch in code[i..=end_quote].chars() {
                if !push_lit_ch(ch, &mut output, &mut width, &mut shortened_at) {
                    return output;
                }
            }
            i = end_quote + 1;
            continue;
        }

        let ch = code[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        i += ch_len;
        if ch.is_whitespace() {
            separated = width != 0;
            continue;
        }
        if separated {
            if !push_ch(' ', &mut output, &mut width, &mut shortened_at) {
                return output;
            }
            separated = false;
        }
        if !push_ch(ch, &mut output, &mut width, &mut shortened_at) {
            return output;
        }
    }
    output
}

/// If `code[start..]` begins with a Rust char/byte-char literal (`'x'`, `'\n'`, `'\u{20}'`),
/// returns the byte index of its closing `'`. Returns `None` for lifetimes like `'a` or `'static`.
fn char_literal_end(code: &str, start: usize) -> Option<usize> {
    let rest = &code[start + 1..];
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if first == '\'' || first == '\n' || first == '\r' {
        return None;
    }
    if first == '\\' {
        // Escaped char literal: scan for closing `'` within a bounded escape length.
        let mut prev_backslash = true;
        for (offset, ch) in chars.take(12) {
            if ch == '\n' || ch == '\r' {
                return None;
            }
            if ch == '\'' && !prev_backslash {
                return Some(start + 1 + offset);
            }
            prev_backslash = ch == '\\' && !prev_backslash;
        }
        None
    } else {
        let (offset, next) = chars.next()?;
        (next == '\'').then_some(start + 1 + offset)
    }
}

/// Value of a float literal such as `30.5`, `1e3`, `2.5_f32` or `(-0.5)`. `18` is none:
/// without a point, an exponent or a suffix it is an integer.
pub(crate) fn float_literal(text: &str) -> Option<f64> {
    parse_float_literal(text).map(|(value, _)| value)
}

/// The value of a float literal, and whether it is written as an `f32` (`1.0_f32`).
fn parse_float_literal(text: &str) -> Option<(f64, bool)> {
    // Most operands are no literal: only what can begin as one is parsed.
    let first = text.trim_start_matches(|c: char| matches!(c, '(' | '-') || c.is_whitespace());
    if !first.starts_with(|c: char| c.is_ascii_digit() || c == '/') {
        return None;
    }
    let mut expr = syn::parse_str::<syn::Expr>(text).ok()?;
    let mut negative = false;
    loop {
        expr = match expr {
            syn::Expr::Paren(inner) => *inner.expr,
            syn::Expr::Group(inner) => *inner.expr,
            syn::Expr::Unary(syn::ExprUnary {
                op: syn::UnOp::Neg(_),
                expr,
                ..
            }) => {
                negative = !negative;
                *expr
            }
            syn::Expr::Lit(syn::ExprLit { lit, .. }) => {
                let (digits, suffix) = match &lit {
                    syn::Lit::Float(lit) => (lit.base10_digits(), lit.suffix()),
                    // To the parser `18_f32` is an integer with a suffix.
                    syn::Lit::Int(lit) if matches!(lit.suffix(), "f32" | "f64") => {
                        (lit.base10_digits(), lit.suffix())
                    }
                    _ => return None,
                };
                let value: f64 = digits.parse().ok()?;
                return Some((if negative { -value } else { value }, suffix == "f32"));
            }
            _ => return None,
        };
    }
}

/// A float literal compared with something that is none.
#[derive(Clone, Copy)]
struct FloatLiteral {
    /// As a value of its type.
    value: f64,
    is_rhs: bool,
    /// Its type is `f32`: by its suffix, or by what it is compared with.
    single: bool,
}

impl FloatLiteral {
    fn of(lhs: &str, rhs: &str, compared: Option<Compared>) -> Option<FloatLiteral> {
        let ((value, suffixed), is_rhs) = match (parse_float_literal(lhs), parse_float_literal(rhs))
        {
            (None, Some(literal)) => (literal, true),
            (Some(literal), None) => (literal, false),
            _ => return None,
        };
        let single = suffixed || compared == Some(Compared::Single);
        Some(FloatLiteral {
            value: if single {
                f64::from(value as f32)
            } else {
                value
            },
            is_rhs,
            single,
        })
    }
}

/// A float of an `f32` literal's type (`single`) as the shortest text that reads back as
/// the same `f32`; else as `show_float`.
fn show_float_as(v: f64, single: bool) -> String {
    if single {
        format!("{:?}", v as f32)
    } else {
        show_float(v)
    }
}

/// Floats in reports: the shortest text that reads back as the same value, so nothing is
/// rounded away.
fn show_float(v: f64) -> String {
    format!("{v:?}")
}

/// The value a comparison with a literal always has under `m`, if it has only one for
/// every value of the other operand's type (`operand`: the least and the greatest).
/// `x > -1` does not compile for an unsigned `x`, and `x < 0` is never true.
fn settled(site: &Site, m: Mutation, operand: Option<(i128, i128)>) -> Option<bool> {
    let SiteKind::Cmp { op, literal, .. } = &site.kind else {
        return None;
    };
    let (op, shift) = match m {
        Mutation::Shift(d) => (*op, d),
        Mutation::Op(op) => (op, 0),
        _ => return None,
    };
    let (low, high) = operand?;
    let (written, number, side) = match literal {
        LiteralSide::Rhs(k) => (*k, k.checked_add(shift)?, 1),
        LiteralSide::Lhs(k) => (*k, k.checked_sub(shift)?, -1),
        LiteralSide::None => return None,
    };
    // A literal past the values of the type is another number there (`255i8`).
    if written < low || written > high {
        return None;
    }
    let at = |value: i128| op.eval_d(value.cmp(&number) as i128 * side);
    let (least, greatest) = (at(low), at(high));
    // `==` and `!=` have the same value at both ends, and another one between them if the
    // number is there.
    let reached = !op.is_ordering() && low <= number && number <= high;
    (least == greatest && !reached).then_some(least)
}

/// The type of what is compared with a literal, as far as it says more than the source.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Compared {
    /// An integer type (or `char`), by its least and greatest value.
    Integer((i128, i128)),
    /// `f32`: so is a literal without a suffix.
    Single,
}

/// [`describe`], with `true` or `false` for a comparison that the type of its operand
/// leaves only one value, and a float literal moved within the type that it has.
pub fn describe_within(site: &Site, m: Mutation, compared: Option<Compared>) -> String {
    let range = match compared {
        Some(Compared::Integer(range)) => Some(range),
        _ => None,
    };
    let m = settled(site, m, range).map_or(m, Mutation::Const);
    describe_as(site, m, compared)
}

/// Source-level form of a mutant.
pub fn describe(site: &Site, m: Mutation) -> String {
    describe_as(site, m, None)
}

fn describe_as(site: &Site, m: Mutation, compared: Option<Compared>) -> String {
    match &site.kind {
        SiteKind::Stmt => format!("delete {}", code_span(&one_line(&site.text))),
        SiteKind::Neg { operand, .. } => code_span(&one_line(operand)),
        SiteKind::Guard { .. } => match m {
            Mutation::Const(value) => {
                format!(
                    "the guard {} replaced by {}",
                    code_span(&one_line(&site.text)),
                    code_span(&value.to_string())
                )
            }
            _ => format!("another guard than {}", code_span(&one_line(&site.text))),
        },
        SiteKind::Field {
            from_base: Some(from_base),
            ..
        } => format!(
            "without the field {} (it is then {})",
            code_span(&one_line(&site.text)),
            code_span(from_base)
        ),
        SiteKind::Field {
            from_base: None, ..
        } => format!("without the field {}", code_span(&one_line(&site.text))),
        SiteKind::Body { name, value, .. } => format!(
            "the body of {} replaced by {}",
            code_span(name),
            code_span(value)
        ),
        SiteKind::Not { operand, .. } => code_span(&one_line(operand)),
        SiteKind::Return { name, option, .. } => match (m, option) {
            (Mutation::Const(false), Some(_)) => format!("{} returning `None`", code_span(name)),
            (Mutation::Const(value), _) => {
                format!(
                    "{} returning {}",
                    code_span(name),
                    code_span(&value.to_string())
                )
            }
            _ => format!("{} returning something else", code_span(name)),
        },
        SiteKind::Range {
            inclusive,
            lhs,
            rhs,
            ..
        } => {
            let dots = if *inclusive { ".." } else { "..=" };
            code_span(&format!("{}{dots}{}", one_line(lhs), one_line(rhs)))
        }
        SiteKind::RangeContains {
            inclusive,
            lhs,
            rhs,
            argument,
            ..
        } => {
            let dots = if *inclusive { ".." } else { "..=" };
            code_span(&format!(
                "({}{dots}{}).contains({})",
                one_line(lhs),
                one_line(rhs),
                one_line(argument)
            ))
        }
        SiteKind::Arm { pattern, .. } => format!(
            "remove the arm {}",
            code_span(&format!("{} => ..", one_line(pattern)))
        ),
        SiteKind::MinMax {
            max,
            receiver,
            argument,
            ..
        } => {
            let other = if *max { "min" } else { "max" };
            code_span(&format!(
                "{}.{other}({})",
                one_line(receiver),
                one_line(argument)
            ))
        }
        SiteKind::SliceEnd {
            first, receiver, ..
        } => {
            let other = if *first { "last" } else { "first" };
            code_span(&format!("{}.{other}()", one_line(receiver)))
        }
        SiteKind::StrAffix {
            receiver, pattern, ..
        } => code_span(&format!(
            "{}.contains({})",
            one_line(receiver),
            one_line(pattern)
        )),
        SiteKind::StrReplace {
            replace_all,
            receiver,
            from,
            to,
            ..
        } => {
            let (r, f, t) = (one_line(receiver), one_line(from), one_line(to));
            if *replace_all {
                code_span(&format!("{r}.replacen({f}, {t}, 1)"))
            } else {
                code_span(&format!("{r}.replace({f}, {t})"))
            }
        }
        SiteKind::Clamp {
            receiver,
            low,
            high,
            ..
        } => match m {
            Mutation::ClampDropLower => {
                code_span(&format!("{}.min({})", one_line(receiver), one_line(high)))
            }
            _ => code_span(&format!("{}.max({})", one_line(receiver), one_line(low))),
        },
        SiteKind::Rounding { op, receiver, .. } => {
            let alt = match m {
                Mutation::RoundAlt2 => op.alt2(),
                _ => op.alt1(),
            };
            code_span(&format!("{}.{}()", one_line(receiver), alt.name()))
        }
        SiteKind::Quantifier {
            all,
            receiver,
            predicate,
            ..
        } => {
            let other = if *all { "any" } else { "all" };
            code_span(&format!(
                "{}.{other}({})",
                one_line(receiver),
                one_line(predicate)
            ))
        }
        SiteKind::Position {
            forward,
            receiver,
            predicate,
            ..
        } => {
            let other = if *forward { "rposition" } else { "position" };
            code_span(&format!(
                "{}.{other}({})",
                one_line(receiver),
                one_line(predicate)
            ))
        }
        SiteKind::SaturatingArith {
            op,
            receiver,
            argument,
            ..
        } => code_span(&format!(
            "{}.{}({})",
            one_line(receiver),
            op.swapped().name(),
            one_line(argument)
        )),
        SiteKind::StrTrim { op, receiver, .. } => {
            let alt = match m {
                Mutation::TrimAlt2 => op.alt2().unwrap_or_else(|| op.alt1()),
                _ => op.alt1(),
            };
            code_span(&format!("{}.{}()", one_line(receiver), alt.name()))
        }
        SiteKind::StrCaseEq {
            receiver, argument, ..
        } => code_span(&format!("{} == {}", one_line(receiver), one_line(argument))),
        SiteKind::Abs { receiver, .. } => {
            format!("{} (without `.abs()`)", code_span(&one_line(receiver)))
        }
        SiteKind::IterLimit { take, receiver, .. } => {
            if *take {
                code_span(&format!("{}.take(usize::MAX)", one_line(receiver)))
            } else {
                code_span(&format!("{}.skip(0)", one_line(receiver)))
            }
        }
        SiteKind::EndianSwap { op, receiver, .. } => {
            code_span(&format!("{}.{}()", one_line(receiver), op.swapped().name()))
        }
        SiteKind::BitCount { op, receiver, .. } => {
            code_span(&format!("{}.{}()", one_line(receiver), op.swapped().name()))
        }
        SiteKind::LoopCtrl { is_break } => {
            if *is_break {
                "`continue`".to_string()
            } else {
                "`break`".to_string()
            }
        }
        SiteKind::LiteralSet {
            receiver,
            argument,
            elements,
            ..
        } => match m {
            Mutation::DropLiteralElem(idx) => {
                if let Some((elem, _, _)) = elements.get(idx as usize) {
                    format!(
                        "without {} in {}",
                        code_span(&one_line(elem)),
                        code_span(&format!(
                            "{}.contains({})",
                            one_line(receiver),
                            one_line(argument)
                        ))
                    )
                } else {
                    format!(
                        "without a literal element in {}",
                        code_span(&format!(
                            "{}.contains({})",
                            one_line(receiver),
                            one_line(argument)
                        ))
                    )
                }
            }
            _ => format!(
                "without a literal element in {}",
                code_span(&format!(
                    "{}.contains({})",
                    one_line(receiver),
                    one_line(argument)
                ))
            ),
        },
        SiteKind::Logic { and, lhs, rhs, .. } => {
            let (lhs, rhs) = (one_line(lhs), one_line(rhs));
            match m {
                // Both operands are still evaluated whenever the original evaluates them;
                // only the value of one is ignored. The forms below say exactly that.
                Mutation::LogicDropRhs if *and => code_span(&format!("{lhs} && {{ {rhs}; true }}")),
                Mutation::LogicDropRhs => code_span(&format!("{lhs} || {{ {rhs}; false }}")),
                Mutation::LogicDropLhs => code_span(&format!("{{ {lhs}; {rhs} }}")),
                _ => code_span(&format!("{lhs} {} {rhs}", if *and { "||" } else { "&&" })),
            }
        }
        SiteKind::Arith {
            op,
            assign,
            lhs,
            rhs,
            ..
        } => {
            let eq = if *assign { "=" } else { "" };
            let other = match m {
                Mutation::ArithSwap2 => op.swapped2().unwrap_or(op.swapped()),
                _ => op.swapped(),
            };
            code_span(&format!(
                "{} {}{eq} {}",
                one_line(lhs),
                other.symbol(),
                one_line(rhs)
            ))
        }
        SiteKind::Cmp {
            op,
            lhs,
            rhs,
            literal,
            ..
        } => {
            let (lhs, rhs) = (one_line(lhs), one_line(rhs));
            let sym = op.symbol();
            match m {
                Mutation::Const(c) => code_span(&c.to_string()),
                Mutation::Op(op2) => code_span(&format!("{lhs} {} {rhs}", op2.symbol())),
                Mutation::Shift(d) => {
                    let display = literal_display_kind(&lhs, &rhs, *literal);
                    match literal {
                        LiteralSide::Rhs(k) => code_span(&format!(
                            "{lhs} {sym} {}",
                            format_shifted_literal(k + d, display)
                        )),
                        // k op rhs + d  <=>  k - d op rhs
                        LiteralSide::Lhs(k) => code_span(&format!(
                            "{} {sym} {rhs}",
                            format_shifted_literal(k - d, display)
                        )),
                        LiteralSide::None => match (op, d) {
                            (CmpOp::Ge, 1) => code_span(&format!("{lhs} > {rhs}")),
                            (CmpOp::Gt, -1) => code_span(&format!("{lhs} >= {rhs}")),
                            (CmpOp::Le, -1) => code_span(&format!("{lhs} < {rhs}")),
                            (CmpOp::Lt, 1) => code_span(&format!("{lhs} <= {rhs}")),
                            // Meant as arithmetic on whole numbers: in the operands' own
                            // type the addition could overflow, the mutant that was run cannot.
                            // tmt:ignore a shift of 0 is never planned, so `>=` is the same
                            (_, d) if d > 0 => {
                                format!(
                                    "{} (without overflow)",
                                    code_span(&format!("{lhs} {sym} {rhs} + {d}"))
                                )
                            }
                            (_, d) => format!(
                                "{} (without overflow)",
                                code_span(&format!("{lhs} {sym} {rhs} - {}", -d))
                            ),
                        },
                    }
                }
                // The moved literal is the value the witness of the gap was checked with,
                // in the literal's type.
                Mutation::ShiftF(d) => match FloatLiteral::of(&lhs, &rhs, compared) {
                    Some(FloatLiteral {
                        value,
                        is_rhs,
                        single,
                    }) => {
                        let moved = crate::plan::moved_literal(value, d, is_rhs, single);
                        let moved = show_float_as(moved, single);
                        code_span(&match is_rhs {
                            true => format!("{lhs} {sym} {moved}"),
                            false => format!("{moved} {sym} {rhs}"),
                        })
                    }
                    // tmt:ignore a shift of 0 is never planned, so any threshold near it is the same
                    _ if d > 0.0 => code_span(&format!("{lhs} {sym} {rhs} + {}", show_float(d))),
                    _ => code_span(&format!("{lhs} {sym} {rhs} - {}", show_float(-d))),
                },
                _ => code_span(&format!("!({lhs} {sym} {rhs})")),
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LiteralDisplay {
    Int,
    Byte,
    Char,
}

fn literal_display_kind(lhs: &str, rhs: &str, literal: LiteralSide) -> LiteralDisplay {
    let text = match literal {
        LiteralSide::Rhs(_) => rhs,
        LiteralSide::Lhs(_) => lhs,
        LiteralSide::None => return LiteralDisplay::Int,
    };
    let Ok(mut expr) = syn::parse_str::<syn::Expr>(text) else {
        return LiteralDisplay::Int;
    };
    loop {
        match expr {
            syn::Expr::Paren(inner) => expr = *inner.expr,
            syn::Expr::Group(inner) => expr = *inner.expr,
            _ => break,
        }
    }
    match expr {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Byte(_),
            ..
        }) => LiteralDisplay::Byte,
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Char(_),
            ..
        }) => LiteralDisplay::Char,
        _ => LiteralDisplay::Int,
    }
}

fn format_byte_lit(b: u8) -> String {
    match b {
        b'\'' => "b'\\''".to_string(),
        b'\\' => "b'\\\\'".to_string(),
        b'\n' => "b'\\n'".to_string(),
        b'\r' => "b'\\r'".to_string(),
        b'\t' => "b'\\t'".to_string(),
        b'\0' => "b'\\0'".to_string(),
        0x20..=0x7e => format!("b'{}'", b as char),
        _ => format!("b'\\x{b:02x}'"),
    }
}

fn ord_to_char(ord: i128) -> Option<char> {
    let u = u32::try_from(ord).ok()?;
    let scalar = if u < 0xD800 {
        u
    } else if u <= 0x10_D7FF {
        u + 0x800
    } else {
        return None;
    };
    char::from_u32(scalar)
}

fn format_shifted_literal(v: i128, display: LiteralDisplay) -> String {
    match display {
        LiteralDisplay::Byte => u8::try_from(v)
            .map(format_byte_lit)
            .unwrap_or_else(|_| v.to_string()),
        LiteralDisplay::Char => ord_to_char(v)
            .map(|c| format!("{c:?}"))
            .unwrap_or_else(|| v.to_string()),
        LiteralDisplay::Int => v.to_string(),
    }
}

fn format_literal_value(v: i128, display: LiteralDisplay) -> String {
    match display {
        LiteralDisplay::Byte => u8::try_from(v)
            .map(|b| format!("{} ({b})", format_byte_lit(b)))
            .unwrap_or_else(|_| v.to_string()),
        LiteralDisplay::Char => ord_to_char(v)
            .map(|c| format!("{c:?} ({})", c as u32))
            .unwrap_or_else(|| v.to_string()),
        LiteralDisplay::Int => v.to_string(),
    }
}

/// The operand values that give `lhs - rhs = d`, in words.
fn input_for(lhs: &str, rhs: &str, literal: LiteralSide, d: i128) -> String {
    let display = literal_display_kind(lhs, rhs, literal);
    match (literal, d) {
        (LiteralSide::Rhs(k), d) => {
            format!(
                "{} = {}",
                code_span(lhs),
                format_literal_value(k + d, display)
            )
        }
        (LiteralSide::Lhs(k), d) => {
            format!(
                "{} = {}",
                code_span(rhs),
                format_literal_value(k - d, display)
            )
        }
        (LiteralSide::None, 0) => format!(
            "{} equal to {} if equality is reachable",
            code_span(lhs),
            code_span(rhs)
        ),
        // tmt:ignore 0 is taken by the arm above, so `>=` is the same
        (LiteralSide::None, d) if d > 0 => {
            format!("{} = {} + {d}", code_span(lhs), code_span(rhs))
        }
        (LiteralSide::None, d) => format!("{} = {} - {}", code_span(lhs), code_span(rhs), -d),
    }
}

fn observed_values(lhs: &str, rhs: &str, literal: LiteralSide, obs: &Obs) -> Option<String> {
    if !obs.valued() {
        return None;
    }
    let display = literal_display_kind(lhs, rhs, literal);
    let ds: Vec<i128> = [obs.max_neg, obs.eq.then_some(0), obs.min_pos]
        .into_iter()
        .flatten()
        .collect();
    let text = match literal {
        LiteralSide::Rhs(k) => {
            let values: Vec<String> = ds
                .iter()
                .map(|d| format_literal_value(k + d, display))
                .collect();
            format!("{} = {}", code_span(lhs), values.join(", "))
        }
        LiteralSide::Lhs(k) => {
            let mut values: Vec<i128> = ds.iter().map(|d| k - d).collect();
            values.sort();
            let values: Vec<String> = values
                .iter()
                .map(|v| format_literal_value(*v, display))
                .collect();
            format!("{} = {}", code_span(rhs), values.join(", "))
        }
        LiteralSide::None => {
            let values: Vec<String> = ds.iter().map(i128::to_string).collect();
            format!(
                "{} - {} = {}",
                code_span(lhs),
                code_span(rhs),
                values.join(", ")
            )
        }
    };
    Some(format!("nearest values the tests passed: {text}"))
}

/// The surviving mutants of the finding at `at`, each given as it is shown and as it was
/// written before. Several can be shown alike, as thresholds that the type of the operand
/// rules out: they are one survivor.
pub(crate) fn name_survivors(at: &mut Location, mutants: Vec<(String, String)>) -> Vec<String> {
    let mut shown: Vec<String> = mutants.iter().map(|(now, _)| now.clone()).collect();
    distinct(&mut shown);
    if mutants.iter().any(|(now, was)| now != was) {
        at.origin.earlier = mutants;
    }
    shown
}

/// Drops the texts that are there already, and keeps the order of the rest.
pub(crate) fn distinct(texts: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    texts.retain(|text| seen.insert(text.clone()));
}

/// Builds the input-gap finding for a comparison site. `None` for gaps that are reported
/// elsewhere (unreached code).
pub fn input_gap_finding(
    file: &str,
    site: &Site,
    gap: &InputGap,
    obs: &Obs,
    verified: bool,
) -> Option<Finding> {
    input_gap_finding_within(file, site, gap, obs, verified, None)
}

/// [`input_gap_finding`] where the type compared with a literal is known.
pub fn input_gap_finding_within(
    file: &str,
    site: &Site,
    gap: &InputGap,
    obs: &Obs,
    verified: bool,
    compared: Option<Compared>,
) -> Option<Finding> {
    input_gap_and_survivors(file, site, gap, obs, verified, compared).map(|(finding, _)| finding)
}

/// The finding with the mutants it names, in the same order. These, and not all that
/// [`InputGap::survivors`] gives, are the ones to run: of the shifts of a float one each
/// way is named, the first that moves the literal in its type.
pub(crate) fn input_gap_and_survivors(
    file: &str,
    site: &Site,
    gap: &InputGap,
    obs: &Obs,
    verified: bool,
    compared: Option<Compared>,
) -> Option<(Finding, Vec<Mutation>)> {
    let SiteKind::Cmp {
        op,
        lhs,
        rhs,
        literal,
        ..
    } = &site.kind
    else {
        return None;
    };
    let (lhs_text, rhs_text) = (one_line(lhs), one_line(rhs));
    // What tells a float shift apart: next to a literal, a value of the other operand
    // (the literal moves the way `describe` writes it, and a shift too small to move it,
    // in its type, is not a different program); else a difference of the two. `None`
    // for a shift that is no mutant passing the tests.
    let float_literal_side = FloatLiteral::of(&lhs_text, &rhs_text, compared);
    let witness = |s: f64| -> Option<f64> {
        let InputGap::EqualNeverObserved {
            float_gap: Some(range),
            never_equal,
            ..
        } = gap
        else {
            return Some(s);
        };
        match float_literal_side {
            Some(FloatLiteral {
                value,
                is_rhs,
                single,
            }) => crate::plan::literal_shift_witness(
                *op,
                s,
                *range,
                *never_equal,
                value,
                is_rhs,
                single,
            ),
            None => crate::plan::float_shift_witness(*op, s, *range, *never_equal),
        }
    };
    // One shift each way: the first that is a mutant.
    let mut shifted = [false; 2];
    let mutations: Vec<Mutation> = (gap.survivors().into_iter())
        .filter(|m| match m {
            Mutation::ShiftF(s) => {
                witness(*s).is_some()
                    && !std::mem::replace(&mut shifted[usize::from(*s > 0.0)], true)
            }
            _ => true,
        })
        .collect();
    let survivors: Vec<(String, String)> = (mutations.iter().copied())
        .map(|m| (describe_within(site, m, compared), describe(site, m)))
        .collect();
    let mut observed = observed_values(&lhs_text, &rhs_text, *literal, obs);
    let (survivor_count, add_tests) = match gap {
        InputGap::Unreached => return None,
        InputGap::OneSided { always } | InputGap::OneOutcome { always, .. } => (
            1,
            vec![format!(
                "an input that makes {} {}",
                code_span(&one_line(&site.text)),
                !always
            )],
        ),
        InputGap::EqualNeverObserved {
            flipped,
            float_gap,
            never_equal,
            flip_left_out,
        } => {
            if let Some((lo, hi)) = float_gap
                && lo.is_finite()
                && hi.is_finite()
            {
                observed = Some(match float_literal_side {
                    Some(FloatLiteral {
                        value,
                        is_rhs,
                        single,
                    }) => {
                        let (operand, least, greatest) = match is_rhs {
                            true => (&lhs_text, value + lo, value + hi),
                            false => (&rhs_text, value - hi, value - lo),
                        };
                        format!(
                            "nearest values the tests passed: {} = {}, {}; any threshold between them passes",
                            code_span(operand),
                            show_float_as(least, single),
                            show_float_as(greatest, single)
                        )
                    }
                    _ => format!(
                        "nearest values the tests passed: {} - {} = {}, {}",
                        code_span(&lhs_text),
                        code_span(&rhs_text),
                        show_float(*lo),
                        show_float(*hi)
                    ),
                });
            }
            if *never_equal || *flip_left_out {
                // Only float shifts: ask for the values that tell each of them apart
                // (other than equal ones where those cannot occur).
                let add: Vec<String> = (mutations.iter().copied())
                    .filter_map(|m| match m {
                        Mutation::ShiftF(s) => witness(s),
                        _ => None,
                    })
                    .map(|w| {
                        // `w` is the operand value next to a literal, else the difference.
                        let (input, d) = match float_literal_side {
                            Some(FloatLiteral {
                                value,
                                is_rhs,
                                single,
                            }) => {
                                let (operand, d) = match is_rhs {
                                    true => (&lhs_text, w - value),
                                    false => (&rhs_text, value - w),
                                };
                                let shown = show_float_as(w, single);
                                (format!("{} = {shown}", code_span(operand)), d)
                            }
                            None => (
                                format!(
                                    "{} - {} = {}",
                                    code_span(&lhs_text),
                                    code_span(&rhs_text),
                                    show_float(w)
                                ),
                                w,
                            ),
                        };
                        let original = op.eval_d(if d > 0.0 { 1 } else { -i128::from(d < 0.0) });
                        format!("{input} (the original gives {original})")
                    })
                    .collect();
                if survivors.is_empty() {
                    return None;
                }
                (survivors.len() as u128, add)
            } else {
                (
                    survivors.len() as u128,
                    vec![format!(
                        "{} equal to {} if equality is reachable (the original gives {}, the mutant {})",
                        code_span(&lhs_text),
                        code_span(&rhs_text),
                        op.eval_d(0),
                        flipped.eval_d(0)
                    )],
                )
            }
        }
        InputGap::Boundary {
            min_shift,
            max_shift,
            missing,
            same,
        } => {
            let add = missing
                .iter()
                .map(|d| {
                    format!(
                        "{}{} (the original gives {})",
                        input_for(&lhs_text, &rhs_text, *literal, *d),
                        if *d == 0 && !matches!(literal, LiteralSide::None) {
                            " if equality is reachable"
                        } else {
                            ""
                        },
                        op.eval_d(*d)
                    )
                })
                .collect();
            // Without the shifts that are no mutants: the expression cannot be a
            // value that tells them from the original.
            (((max_shift - min_shift) - (same.1 - same.0)) as u128, add)
        }
    };
    let mut at = location(file, site);
    let survivors = name_survivors(&mut at, survivors);
    let finding = Finding::InputGap {
        at,
        survivors,
        survivor_count,
        add_tests,
        observed,
        tests: vec![],
        verified,
        likely_equivalent: None,
    };
    Some((finding, mutations))
}

/// Marks an input gap at a site whose operands cannot be other than what the tests gave it:
/// every input is like those, and the mutants that passed them pass all.
pub(crate) fn mark_fixed(finding: &mut Finding, site: &Site, fixed: Fixed) {
    let Finding::InputGap {
        survivors,
        add_tests,
        likely_equivalent,
        ..
    } = finding
    else {
        return;
    };
    let (reason, comment) = match (&site.kind, fixed) {
        (SiteKind::Arith { op, lhs, rhs, .. }, Fixed::Bits) => {
            let other = match op {
                ArithOp::BitOr => ArithOp::BitXor,
                ArithOp::BitXor => ArithOp::BitOr,
                _ => return,
            };
            // Not `&`: that it agreed says nothing of common bits.
            let swapped = describe(site, Mutation::ArithSwap2);
            if op.second(false) != Some(other) || *survivors != [swapped] {
                return;
            }
            (
                format!(
                    "{} and {} are constants without a common bit, for which {} and {} agree",
                    code_span(&one_line(lhs)),
                    code_span(&one_line(rhs)),
                    code_span(op.symbol()),
                    code_span(other.symbol())
                ),
                format!(":{}] constants without a common bit", other.symbol()),
            )
        }
        (SiteKind::Cmp { .. }, Fixed::Sizes) => (
            format!(
                "{} compares sizes that are constants of the build target",
                code_span(&one_line(&site.text))
            ),
            "] constant for the build target".to_string(),
        ),
        (SiteKind::Cmp { .. }, Fixed::NoData) => (
            format!(
                "the operands of {} are arrays without elements, or `()`, in this build",
                code_span(&one_line(&site.text))
            ),
            "] operands without data".to_string(),
        ),
        _ => return,
    };
    // There is no input to ask for.
    add_tests.clear();
    *likely_equivalent = Some(LikelyEquivalent {
        reason,
        ignore_comment: format!("// tmt:ignore[input_gap@{}{comment}", site.column),
    });
}

/// Input gap at `a && b` / `a || b`: one operand never decides the result in any test.
pub fn logic_gap_finding(
    file: &str,
    site: &Site,
    gap: LogicGap,
    verified: bool,
) -> Option<Finding> {
    let SiteKind::Logic { and, lhs, rhs, .. } = &site.kind else {
        return None;
    };
    let (lhs, rhs) = (one_line(lhs), one_line(rhs));
    let (mutation, add) = match (gap, and) {
        (LogicGap::Unreached, _) => return None,
        (LogicGap::RhsNeverDecides, true) => (
            Mutation::LogicDropRhs,
            format!(
                "a case where {} is true and {} is false",
                code_span(&lhs),
                code_span(&rhs)
            ),
        ),
        (LogicGap::RhsNeverDecides, false) => (
            Mutation::LogicDropRhs,
            format!(
                "a case where {} is false and {} is true",
                code_span(&lhs),
                code_span(&rhs)
            ),
        ),
        (LogicGap::LhsNeverDecides, true) => (
            Mutation::LogicDropLhs,
            format!("a case where {} is false", code_span(&lhs)),
        ),
        (LogicGap::LhsNeverDecides, false) => (
            Mutation::LogicDropLhs,
            format!("a case where {} is true", code_span(&lhs)),
        ),
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, mutation)],
        survivor_count: 1,
        add_tests: vec![add],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Whether two operands are written alike, but for spaces, comments and the parentheses
/// around them.
fn is_same_expression(left: &str, right: &str) -> bool {
    let tokens = |text: &str| {
        let mut expr = syn::parse_str::<syn::Expr>(text).ok()?;
        while let syn::Expr::Paren(inner) = expr {
            expr = *inner.expr;
        }
        Some(quote::quote!(#expr).to_string())
    };
    left == right || tokens(left).is_some_and(|left| Some(left) == tokens(right))
}

/// Input gap at `a && b` / `a || b` for the other operator, where no test gave the operands
/// different values. `None` where they are one expression: the two operators are then the
/// same for every input.
pub fn logic_swap_gap_finding(file: &str, site: &Site, verified: bool) -> Option<Finding> {
    let SiteKind::Logic { lhs, rhs, .. } = &site.kind else {
        return None;
    };
    if is_same_expression(lhs, rhs) {
        return None;
    }
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::LogicSwap)],
        survivor_count: 1,
        add_tests: vec![format!(
            "a case where only one of {} and {} is true",
            code_span(&one_line(lhs)),
            code_span(&one_line(rhs))
        )],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at `v.first()` / `v.last()`: no test gave more than one element.
pub fn slice_end_gap_finding(file: &str, site: &Site, verified: bool) -> Option<Finding> {
    let SiteKind::SliceEnd { receiver, .. } = &site.kind else {
        return None;
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::OtherEnd)],
        survivor_count: 1,
        add_tests: vec![format!(
            "{} with two or more elements, the first different from the last",
            code_span(&one_line(receiver))
        )],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at `a.max(b)` / `a.min(b)`: the two operands were equal in every test.
pub fn min_max_gap_finding(file: &str, site: &Site, verified: bool) -> Option<Finding> {
    let SiteKind::MinMax {
        receiver, argument, ..
    } = &site.kind
    else {
        return None;
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::MinMax)],
        survivor_count: 1,
        add_tests: vec![format!(
            "{} different from {}",
            code_span(&one_line(receiver)),
            code_span(&one_line(argument))
        )],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at `s.starts_with(p)` / `s.ends_with(p)`: no test passed a string containing `p`
/// away from the prefix/suffix position.
pub fn str_affix_gap_finding(file: &str, site: &Site, verified: bool) -> Option<Finding> {
    let SiteKind::StrAffix {
        starts,
        receiver,
        pattern,
        ..
    } = &site.kind
    else {
        return None;
    };
    let where_else = if *starts { "start" } else { "end" };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::StrContains)],
        survivor_count: 1,
        add_tests: vec![format!(
            "{} containing {} somewhere other than the {where_else}",
            code_span(&one_line(receiver)),
            code_span(&one_line(pattern))
        )],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at `s.replace(a, b)` / `s.replacen(a, b, 1)`: no test had `a` occur more than once.
pub fn str_replace_gap_finding(file: &str, site: &Site, verified: bool) -> Option<Finding> {
    let SiteKind::StrReplace { receiver, from, .. } = &site.kind else {
        return None;
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::StrReplaceMultiplicity)],
        survivor_count: 1,
        add_tests: vec![format!(
            "{} containing {} more than once",
            code_span(&one_line(receiver)),
            code_span(&one_line(from))
        )],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at `x.clamp(lo, hi)`: no test crossed the dropped bound.
pub fn clamp_gap_finding(
    file: &str,
    site: &Site,
    mutation: Mutation,
    verified: bool,
) -> Option<Finding> {
    let SiteKind::Clamp {
        receiver,
        low,
        high,
        ..
    } = &site.kind
    else {
        return None;
    };
    let advice = if mutation == Mutation::ClampDropLower {
        format!(
            "{} below the lower clamp bound {}",
            code_span(&one_line(receiver)),
            code_span(&one_line(low))
        )
    } else {
        format!(
            "{} above the upper clamp bound {}",
            code_span(&one_line(receiver)),
            code_span(&one_line(high))
        )
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, mutation)],
        survivor_count: 1,
        add_tests: vec![advice],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at `x.floor()` / `.ceil()` / `.round()` / `.trunc()`: no test distinguished the rounding mode.
pub fn rounding_gap_finding(
    file: &str,
    site: &Site,
    mutation: Mutation,
    verified: bool,
) -> Option<Finding> {
    let SiteKind::Rounding {
        op,
        receiver,
        non_negative,
        ..
    } = &site.kind
    else {
        return None;
    };
    let alt = if mutation == Mutation::RoundAlt2 {
        op.alt2()
    } else {
        op.alt1()
    };
    let floor_trunc_pair = matches!(
        (*op, alt),
        (
            crate::instrument::RoundingOp::Floor,
            crate::instrument::RoundingOp::Trunc
        ) | (
            crate::instrument::RoundingOp::Trunc,
            crate::instrument::RoundingOp::Floor
        )
    );
    let likely_equivalent = (*non_negative && floor_trunc_pair).then(|| LikelyEquivalent {
        reason: format!(
            "{} appears non-negative, where `floor()` and `trunc()` agree",
            code_span(&one_line(receiver))
        ),
        ignore_comment: format!(
            "// tmt:ignore[input_gap@{}:{}] receiver is non-negative (floor == trunc)",
            site.column,
            alt.name()
        ),
    });
    let add_tests = if likely_equivalent.is_some() {
        vec![]
    } else {
        let differs = if *non_negative {
            op.differs_for_non_negative(alt)
        } else {
            op.differs_for(alt)
        };
        vec![format!(
            "{} that is {differs}",
            code_span(&one_line(receiver))
        )]
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, mutation)],
        survivor_count: 1,
        add_tests,
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent,
    })
}

/// Input gap at `a.saturating_{add,sub,mul}(b)` / `a.wrapping_{add,sub,mul}(b)`:
/// no test produced a different result under the swapped arithmetic mode.
pub fn saturating_gap_finding(file: &str, site: &Site, verified: bool) -> Option<Finding> {
    let SiteKind::SaturatingArith {
        op,
        receiver,
        argument,
        ..
    } = &site.kind
    else {
        return None;
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::SaturatingSwap)],
        survivor_count: 1,
        add_tests: vec![format!(
            "{} and {} where {} differs from {} ({})",
            code_span(&one_line(receiver)),
            code_span(&one_line(argument)),
            code_span(op.name()),
            code_span(op.swapped().name()),
            op.overflow_phrase()
        )],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at `s.trim()` / `.trim_start()` / `.trim_end()`: no test had whitespace on the dropped side.
pub fn str_trim_gap_finding(
    file: &str,
    site: &Site,
    mutation: Mutation,
    verified: bool,
) -> Option<Finding> {
    let SiteKind::StrTrim { op, receiver, .. } = &site.kind else {
        return None;
    };
    let alt = if mutation == Mutation::TrimAlt2 {
        op.alt2().unwrap_or_else(|| op.alt1())
    } else {
        op.alt1()
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, mutation)],
        survivor_count: 1,
        add_tests: vec![format!(
            "{} with {}",
            code_span(&one_line(receiver)),
            op.whitespace_phrase(alt)
        )],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at `a.eq_ignore_ascii_case(b)`: no test matched only when ignoring ASCII case.
pub fn str_case_eq_gap_finding(file: &str, site: &Site, verified: bool) -> Option<Finding> {
    let SiteKind::StrCaseEq {
        receiver, argument, ..
    } = &site.kind
    else {
        return None;
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::StrExactEq)],
        survivor_count: 1,
        add_tests: vec![format!(
            "{} and {} that match only when ignoring ASCII case",
            code_span(&one_line(receiver)),
            code_span(&one_line(argument))
        )],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at `x.abs()`: no test passed a negative value.
pub fn abs_gap_finding(file: &str, site: &Site, verified: bool) -> Option<Finding> {
    let SiteKind::Abs { receiver, .. } = &site.kind else {
        return None;
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::DropAbs)],
        survivor_count: 1,
        add_tests: vec![format!("negative {}", code_span(&one_line(receiver)))],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at `iter.take(n)` / `iter.skip(n)`: count was always `usize::MAX` / `0`.
pub fn iter_limit_gap_finding(file: &str, site: &Site, verified: bool) -> Option<Finding> {
    let SiteKind::IterLimit { take, count, .. } = &site.kind else {
        return None;
    };
    let advice = if *take {
        format!(
            "{} smaller than `usize::MAX` with more elements than {}",
            code_span(&one_line(count)),
            code_span(&one_line(count))
        )
    } else {
        format!("non-zero {}", code_span(&one_line(count)))
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::IterLimitDrop)],
        survivor_count: 1,
        add_tests: vec![advice],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at `x.to_be_bytes()` / `to_le_bytes()` / `to_be()` / `to_le()`:
/// every observed value was byte-palindromic (`x == x.swap_bytes()`).
pub fn endian_gap_finding(file: &str, site: &Site, verified: bool) -> Option<Finding> {
    let SiteKind::EndianSwap { receiver, .. } = &site.kind else {
        return None;
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::EndianSwap)],
        survivor_count: 1,
        add_tests: vec![format!(
            "{} with asymmetric bytes (e.g. `0x0102`)",
            code_span(&one_line(receiver))
        )],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at `x.leading_zeros()` / `trailing_zeros()` / `leading_ones()` / `trailing_ones()`:
/// every observed value had equal leading and trailing counts.
pub fn bit_count_gap_finding(file: &str, site: &Site, verified: bool) -> Option<Finding> {
    let SiteKind::BitCount { op, receiver, .. } = &site.kind else {
        return None;
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::BitCountSwap)],
        survivor_count: 1,
        add_tests: vec![format!(
            "{} where {} differs from {}",
            code_span(&one_line(receiver)),
            code_span(op.name()),
            code_span(op.swapped().name())
        )],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at a `-> bool` function that returned the same value in every test.
pub fn return_gap_finding(
    file: &str,
    site: &Site,
    always: bool,
    verified: bool,
) -> Option<Finding> {
    let SiteKind::Return { name, option, .. } = &site.kind else {
        return None;
    };
    let other = match (option, always) {
        (None, always) => format!("{}", !always),
        (Some(_), false) => "`Some`".to_string(),
        (Some(_), true) => "`None`".to_string(),
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::Const(always))],
        survivor_count: 1,
        add_tests: vec![format!("a case where {} returns {other}", code_span(name))],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at a `(a..b).contains(x)` / `(a..=b).contains(x)` site where no test passed
/// an input equal to the upper endpoint `b` (with `a <= b`), so flipping `..` <-> `..=`
/// cannot change the result for any test.
pub fn range_contains_gap_finding(file: &str, site: &Site, verified: bool) -> Option<Finding> {
    let SiteKind::RangeContains {
        lhs, rhs, argument, ..
    } = &site.kind
    else {
        return None;
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::RangeEnd)],
        survivor_count: 1,
        add_tests: vec![format!(
            "a case where {} equals {} (with {})",
            code_span(&one_line(argument)),
            code_span(&one_line(rhs)),
            code_span(&format!("{} <= {}", one_line(lhs), one_line(rhs)))
        )],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at a `[lit1, lit2, ...].contains(&x)` site where no test matched one of the
/// literal elements, so removing that element cannot change the result for any test.
pub fn literal_set_gap_finding(
    file: &str,
    site: &Site,
    elem_idx: u8,
    verified: bool,
) -> Option<Finding> {
    let SiteKind::LiteralSet {
        argument, elements, ..
    } = &site.kind
    else {
        return None;
    };
    let (elem, _, _) = elements.get(elem_idx as usize)?;
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::DropLiteralElem(elem_idx))],
        survivor_count: 1,
        add_tests: vec![format!(
            "a case where {} matches {}",
            code_span(&one_line(argument)),
            code_span(&one_line(elem))
        )],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// Input gap at the guard of a match arm that had the same value in every test.
pub fn guard_gap_finding(file: &str, site: &Site, always: bool, verified: bool) -> Finding {
    Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, Mutation::Const(always))],
        survivor_count: 1,
        add_tests: vec![format!(
            "a case where the guard {} is {}",
            code_span(&one_line(&site.text)),
            !always
        )],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    }
}

/// Input gap at an arithmetic operator: the swapped operator computes the same value on
/// every pair of operands the tests pass.
pub fn arith_gap_finding(
    file: &str,
    site: &Site,
    mutation: Mutation,
    verified: bool,
) -> Option<Finding> {
    let SiteKind::Arith {
        op,
        assign,
        lhs,
        rhs,
        ..
    } = &site.kind
    else {
        return None;
    };
    let (lhs, rhs) = (one_line(lhs), one_line(rhs));
    let eq = if *assign { "=" } else { "" };
    let other = match mutation {
        Mutation::ArithSwap2 => op.second(*assign)?,
        _ => op.swapped(),
    };
    let add = match (op, other) {
        (ArithOp::Add, ArithOp::Sub) | (ArithOp::Sub, ArithOp::Add) => {
            format!("{} other than 0", code_span(&rhs))
        }
        (ArithOp::BitOr, ArithOp::BitXor) | (ArithOp::BitXor, ArithOp::BitOr) => format!(
            "operands where {} and {} share at least one set bit (if their bits are disjoint by construction, {} and {} are equivalent)",
            code_span(&lhs),
            code_span(&rhs),
            code_span(op.symbol()),
            code_span(other.symbol())
        ),
        _ => format!(
            "operands for which {} and {} differ",
            code_span(&format!("{lhs} {}{eq} {rhs}", op.symbol())),
            code_span(&format!("{lhs} {}{eq} {rhs}", other.symbol()))
        ),
    };
    Some(Finding::InputGap {
        at: location(file, site),
        survivors: vec![describe(site, mutation)],
        survivor_count: 1,
        add_tests: vec![add],
        observed: None,
        tests: vec![],
        verified,
        likely_equivalent: None,
    })
}

/// The report as SARIF 2.1.0, with file names relative to the repository root.
pub fn render_sarif(report: &Report) -> String {
    serde_json::to_string_pretty(&sarif_document(vec![sarif_run(report)]))
        .expect("JSON values serialise")
}

/// The CLI's workspace SARIF has one run per member, the analysed ones in report order
/// and then those whose analysis could not run (`failed`: package and what went wrong).
/// A member that failed is a run that says so: a document without it would read as a
/// package with nothing to report. Each run has an id of its own, by which a service
/// that takes several runs of one tool keeps them apart.
#[doc(hidden)]
pub fn workspace_sarif(reports: &[Report], failed: &[(String, String)]) -> impl std::fmt::Display {
    workspace_sarif_interrupted(reports, failed, &[], false)
}

/// Workspace SARIF helper that also emits an unsuccessful interrupted run when
/// the workspace run stopped before any member produced a report or error, and a run
/// with a note for each member there was nothing to run for. These alone are no success.
#[doc(hidden)]
pub fn workspace_sarif_interrupted(
    reports: &[Report],
    failed: &[(String, String)],
    left_out: &[(String, String)],
    interrupted: bool,
) -> impl std::fmt::Display {
    let category = |package: &str| serde_json::json!({ "id": format!("tmt/{package}/") });
    let mut runs: Vec<serde_json::Value> = reports
        .iter()
        .map(|report| {
            let mut run = sarif_run(report);
            run["properties"]["package"] = serde_json::json!(report.package);
            run["automationDetails"] = category(&report.package);
            run["invocations"] =
                serde_json::json!([{ "executionSuccessful": !report.interrupted }]);
            run
        })
        .collect();
    for (package, error) in failed {
        runs.push(serde_json::json!({
            "tool": sarif_tool(),
            "automationDetails": category(package),
            "invocations": [{
                "executionSuccessful": false,
                "toolExecutionNotifications": [{
                    "level": "error",
                    "message": { "text": error },
                }],
            }],
            "properties": { "package": package },
            "results": [],
        }));
    }
    for (package, reason) in left_out {
        runs.push(serde_json::json!({
            "tool": sarif_tool(),
            "automationDetails": category(package),
            "invocations": [{
                "executionSuccessful": !(reports.is_empty() && failed.is_empty()),
                "toolExecutionNotifications": [{
                    "level": "note",
                    "message": { "text": format!("skipped: {reason}") },
                }],
            }],
            "properties": { "package": package },
            "results": [],
        }));
    }
    if interrupted && !reports.iter().any(|report| report.interrupted) {
        runs.push(serde_json::json!({
            "tool": sarif_tool(),
            "invocations": [{ "executionSuccessful": false }],
            "properties": { "interrupted": true },
            "results": [],
        }));
    }
    sarif_document(runs)
}

/// A path as the URI reference SARIF wants: `/` between its parts, and in the parts
/// every byte that is not plainly allowed in one (a space, `#`, `%`, what is not ASCII)
/// written as `%XX`. Rejects absolute paths, Windows drive letters, UNC paths, Windows
/// root-relative paths, and `..` segments that escape the repository root.
fn sarif_uri(prefix: &str, file: &str) -> Option<String> {
    sarif_uri_for(prefix, file, cfg!(windows))
}

fn is_non_relative_sarif_path(raw: &str, backslash_is_separator: bool) -> bool {
    if raw.starts_with('/') || raw.starts_with("\\\\") {
        return true;
    }
    if backslash_is_separator && raw.starts_with('\\') {
        return true;
    }
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn encode_sarif_segment(segment: &str) -> String {
    let mut uri = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                uri.push(byte as char)
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

fn sarif_uri_for(prefix: &str, file: &str, backslash_is_separator: bool) -> Option<String> {
    if file.is_empty()
        || is_non_relative_sarif_path(prefix, backslash_is_separator)
        || is_non_relative_sarif_path(file, backslash_is_separator)
    {
        return None;
    }
    let combined = if prefix.is_empty() {
        std::borrow::Cow::Borrowed(file)
    } else {
        let sep = if prefix.ends_with('/') || (backslash_is_separator && prefix.ends_with('\\')) {
            ""
        } else {
            "/"
        };
        std::borrow::Cow::Owned(format!("{prefix}{sep}{file}"))
    };
    let mut segments: Vec<String> = Vec::new();
    for raw_seg in combined.split(|c| c == '/' || (backslash_is_separator && c == '\\')) {
        if raw_seg.is_empty() || raw_seg == "." {
            continue;
        }
        if raw_seg == ".." {
            segments.pop()?;
            continue;
        }
        segments.push(encode_sarif_segment(raw_seg));
    }
    if segments.is_empty() {
        return None;
    }
    Some(segments.join("/"))
}

/// The fingerprints of a finding's SARIF result: its [`finding_id`] (`tmtFindingId/v2`,
/// without what sets the findings of one place apart, so that a service keeps knowing the
/// results of earlier versions) and what tells it apart from the other findings of
/// the run (`tmtFindingId/v3`). A `weakened-test` result has the v3 fingerprint of the
/// finding it is about, so v3 is unique among the results of one rule, not across rules.
struct SarifFingerprints<'a> {
    id: &'a str,
    variant: String,
}

/// The `tmtFindingId/v3` of each finding, `None` for one without an id.
///
/// One site can have several findings of one kind (the two bounds of a `clamp`, the
/// two other roundings, each element of a set of literals), and those share their
/// [`finding_id`]. The v3 fingerprint adds the surviving mutants, sorted and written as
/// a JSON array, so it names the variant and stays the same from run to run. Findings
/// that are alike in that too get `#1`, `#2`, ... after the first, in report order. A
/// key without a suffix ends in `]` and one with a suffix in a digit, and a suffix is
/// counted per key, so no two findings of a run have the same v3 fingerprint.
fn sarif_variant_fingerprints(findings: &[Finding]) -> Vec<Option<String>> {
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    findings
        .iter()
        .map(|finding| {
            let id = shared_finding_id(&finding.at().id);
            if id.is_empty() {
                return None;
            }
            // In the wording they had when the fingerprint was introduced.
            let mut survivors = finding.earlier_survivors();
            survivors.sort_unstable();
            let key = format!(
                "{id}|{}",
                serde_json::to_string(&survivors).expect("strings serialise")
            );
            let count = seen.entry(key.clone()).or_insert(0);
            let fingerprint = if *count == 0 {
                key
            } else {
                format!("{key}#{count}")
            };
            *count += 1;
            Some(fingerprint)
        })
        .collect()
}

/// The `tmtFindingId/v3` of each `weakened-test` result, `None` for one without an id.
///
/// The driver lists one weakened location per weakened finding it reports, in report
/// order, and the variants of one site share that location. So each location takes the
/// v3 fingerprint of the first finding it names that no earlier location took, and the
/// `weakened-test` results of one site are told apart as their findings are. A location
/// no finding is left for gets its id, with `#1`, `#2`, ... after the first such one.
fn sarif_weakened_fingerprints(
    report: &Report,
    variants: &[Option<String>],
) -> Vec<Option<String>> {
    let mut taken = vec![false; report.findings.len()];
    let mut unmatched: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    report
        .weakened
        .iter()
        .map(|at| {
            if at.id.is_empty() {
                return None;
            }
            let named = report.findings.iter().enumerate().position(|(i, finding)| {
                !taken[i] && variants[i].is_some() && weakened_location_matches(at, finding.at())
            });
            if let Some(i) = named {
                taken[i] = true;
                return variants[i].clone();
            }
            let id = shared_finding_id(&at.id);
            let count = unmatched.entry(id).or_insert(0);
            let fingerprint = if *count == 0 {
                id.to_string()
            } else {
                format!("{id}#{count}")
            };
            *count += 1;
            Some(fingerprint)
        })
        .collect()
}

fn sarif_result(
    rule_id: &str,
    level: &str,
    text: String,
    fingerprints: Option<SarifFingerprints<'_>>,
    prefix: &str,
    at: &Location,
    properties: Option<serde_json::Value>,
) -> serde_json::Value {
    let mut result = serde_json::json!({
        "ruleId": rule_id,
        "level": level,
        "message": { "text": text },
    });
    if let Some(fingerprints) = fingerprints.filter(|f| !f.id.is_empty()) {
        // What the service tells a finding of one run from that of another by.
        result["partialFingerprints"] = serde_json::json!({
            "tmtFindingId/v2": fingerprints.id,
            "tmtFindingId/v3": fingerprints.variant,
        });
    }
    if let Some(uri) = sarif_uri(prefix, &at.file) {
        let mut region = serde_json::Map::new();
        region.insert("startLine".to_string(), serde_json::json!(at.line));
        if at.column >= 1 {
            region.insert("startColumn".to_string(), serde_json::json!(at.column));
            // The end column is the one after the last character, as in SARIF.
            if let Some((line, column)) = at.end.filter(|end| *end > (at.line, at.column)) {
                region.insert("endLine".to_string(), serde_json::json!(line));
                region.insert("endColumn".to_string(), serde_json::json!(column));
            }
        }
        result["locations"] = serde_json::json!([{
            "physicalLocation": {
                "artifactLocation": { "uri": uri },
                "region": region
            }
        }]);
    }
    if let Some(props) = properties {
        result["properties"] = props;
    }
    result
}

fn sarif_finding_properties(finding: &Finding) -> serde_json::Value {
    let at = finding.at();
    let mut props = serde_json::Map::new();
    props.insert("kind".to_string(), serde_json::json!(finding.kind()));
    if !at.id.is_empty() {
        props.insert("findingId".to_string(), serde_json::json!(at.id));
    }
    if !at.item.is_empty() {
        props.insert("item".to_string(), serde_json::json!(at.item));
    }
    if !at.code.is_empty() {
        props.insert("code".to_string(), serde_json::json!(at.code));
    }
    props.insert(
        "survivors".to_string(),
        serde_json::json!(finding.survivors()),
    );
    match finding {
        Finding::InputGap {
            survivor_count,
            add_tests,
            observed,
            tests,
            verified,
            likely_equivalent,
            ..
        } => {
            let count = SurvivorCountFields::of(*survivor_count);
            props.insert("survivorCount".to_string(), serde_json::json!(count.number));
            if let Some(exact) = count.exact {
                props.insert("survivorCountExact".to_string(), serde_json::json!(exact));
            }
            props.insert("verified".to_string(), serde_json::json!(verified));
            if let Some(obs) = observed {
                props.insert("observed".to_string(), serde_json::json!(obs));
            }
            if !add_tests.is_empty() {
                props.insert("addTests".to_string(), serde_json::json!(add_tests));
            }
            if !tests.is_empty() {
                props.insert("tests".to_string(), serde_json::json!(tests));
            }
            if let Some(eq) = likely_equivalent {
                props.insert("likelyEquivalent".to_string(), serde_json::json!(eq));
            }
        }
        Finding::AssertionGap {
            tests,
            effects,
            effects_of,
            effects_missing,
            witness,
            likely_equivalent,
            ..
        } => {
            if !tests.is_empty() {
                props.insert("tests".to_string(), serde_json::json!(tests));
            }
            if !effects.is_empty() {
                props.insert("effects".to_string(), serde_json::json!(effects));
            }
            if let Some(of) = effects_of {
                props.insert("effectsOf".to_string(), serde_json::json!(of));
            }
            if let Some(reason) = effects_missing {
                props.insert("effectsMissing".to_string(), serde_json::json!(reason));
            }
            if let Some(w) = witness {
                props.insert("witness".to_string(), serde_json::json!(w));
            }
            if let Some(eq) = likely_equivalent {
                props.insert("likelyEquivalent".to_string(), serde_json::json!(eq));
            }
        }
        Finding::Survivor {
            witness,
            change_since,
            advice,
            likely_equivalent,
            ..
        } => {
            if let Some(w) = witness {
                props.insert("witness".to_string(), serde_json::json!(w));
            }
            if let Some(rev) = change_since {
                props.insert("changeSince".to_string(), serde_json::json!(rev));
            }
            if let Some(adv) = advice {
                props.insert("advice".to_string(), serde_json::json!(adv));
            }
            if let Some(eq) = likely_equivalent {
                props.insert("likelyEquivalent".to_string(), serde_json::json!(eq));
            }
        }
    }
    serde_json::Value::Object(props)
}

fn sarif_tool() -> serde_json::Value {
    serde_json::json!({ "driver": {
        "name": "tmt",
        "version": env!("CARGO_PKG_VERSION"),
        "rules": [
            { "id": "input-gap", "shortDescription": { "text": "No test input tells this mutant from the original" } },
            { "id": "assertion-gap", "shortDescription": { "text": "Tests run the mutated code and still pass" } },
            { "id": "untested-change", "shortDescription": { "text": "Changed code since the base revision has surviving mutants" } },
            { "id": "survivor", "shortDescription": { "text": "A mutant built on its own passes every test; why is not known" } },
            { "id": "unstable-prediction", "shortDescription": { "text": "A predicted survivor failed when re-run; tests may be non-deterministic" } },
            { "id": "weakened-test", "shortDescription": { "text": "Tests since the base revision stopped catching a mutant in unchanged code" } },
            { "id": "audit-disagreement", "shortDescription": { "text": "Audit found a mismatch between selective/probe results and full/source execution" } }
        ]
    } })
}

fn sarif_document(runs: Vec<serde_json::Value>) -> serde_json::Value {
    let mut document = serde_json::json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
    });
    document["runs"] = serde_json::Value::Array(runs);
    document
}

fn sarif_run(report: &Report) -> serde_json::Value {
    let prefix = report.analysis.package_path.as_str();
    let variants = sarif_variant_fingerprints(&report.findings);
    let weakened_variants = sarif_weakened_fingerprints(report, &variants);
    let mut results: Vec<serde_json::Value> = report
        .findings
        .iter()
        .zip(variants)
        .map(|(finding, variant)| {
            let (kind, at) = finding_parts(finding);
            let rule = match kind {
                "INPUT GAP" => "input-gap",
                "ASSERTION GAP" => "assertion-gap",
                "UNTESTED CHANGE" => "untested-change",
                _ => "survivor",
            };
            let text = format!(
                "{}: {}",
                code_span(&at.code),
                finding_body(finding, false).join("; ")
            );
            let fingerprints = variant.map(|variant| SarifFingerprints {
                id: shared_finding_id(&at.id),
                variant,
            });
            sarif_result(
                rule,
                "warning",
                text,
                fingerprints,
                prefix,
                at,
                Some(sarif_finding_properties(finding)),
            )
        })
        .collect();
    for at in &report.unstable {
        results.push(sarif_result(
            "unstable-prediction",
            "error",
            format!("{}: trace predicted a survivor, but the re-run failed (tests may not be deterministic)", code_span(&at.code)),
            None,
            prefix,
            at,
            None,
        ));
    }
    for (at, variant) in report.weakened.iter().zip(weakened_variants) {
        let fingerprints = variant.map(|variant| SarifFingerprints {
            id: shared_finding_id(&at.id),
            variant,
        });
        results.push(sarif_result(
            "weakened-test",
            "warning",
            format!(
                "{}: mutant in unchanged code now survives after test changes",
                code_span(&at.code)
            ),
            fingerprints,
            prefix,
            at,
            None,
        ));
    }
    if let Some(audit) = &report.audit {
        for at in &audit.disagreements {
            results.push(sarif_result(
                "audit-disagreement",
                "error",
                format!(
                    "{}: survived selective tests, but failed when audited against all tests",
                    code_span(&at.code)
                ),
                None,
                prefix,
                at,
                None,
            ));
        }
        for diff in &audit.source_disagreements {
            results.push(sarif_result(
                "audit-disagreement",
                "error",
                format!(
                    "{} ({}): {} as a probe, {} built from source",
                    code_span(&diff.at.code),
                    diff.mutant,
                    diff.as_probe,
                    diff.built
                ),
                None,
                prefix,
                &diff.at,
                None,
            ));
        }
        for diff in &audit.trace_differences {
            let text = if diff.rerun_failed && diff.records == 0 {
                format!(
                    "audit trace re-run for {} did not pass (tests may not be deterministic)",
                    code_span(&diff.binary)
                )
            } else if diff.rerun_failed {
                format!(
                    "audit trace re-run for {} did not pass and differed in {} records",
                    code_span(&diff.binary),
                    diff.records
                )
            } else {
                format!(
                    "audit trace for {} differed between two runs ({} records)",
                    code_span(&diff.binary),
                    diff.records
                )
            };
            results.push(serde_json::json!({
                "ruleId": "audit-disagreement",
                "level": "error",
                "message": { "text": text }
            }));
        }
    }
    let mut properties = serde_json::json!({
        "analysis": report.analysis,
        "evaluation": report.evaluation,
        "skipped": report.skipped,
    });
    if let Some(audit) = &report.audit {
        properties["audit"] = serde_json::json!(audit);
    }
    if report.interrupted {
        properties["interrupted"] = serde_json::json!(true);
    }
    if report.external_sigkills > 0 {
        properties["external_sigkills"] = serde_json::json!(report.external_sigkills);
    }
    if report.failed_builds > 0 {
        properties["failed_builds"] = serde_json::json!(report.failed_builds);
    }
    if let Some(timings) = &report.timings {
        properties["timings"] = serde_json::json!(timings);
    }
    let mut run = serde_json::json!({
        "tool": sarif_tool(),
        "columnKind": "unicodeCodePoints",
        // What was looked at: a run of a part says nothing about the rest.
        "properties": properties,
    });
    run["results"] = serde_json::Value::Array(results);
    run
}

/// `failed_builds` as words: "1 build ended without a verdict".
fn failed_builds_phrase(count: usize) -> String {
    if count == 1 {
        "1 build ended without a verdict".to_string()
    } else {
        format!("{count} builds ended without a verdict")
    }
}

fn list(items: &[String], limit: usize) -> String {
    let shown: Vec<&str> = items.iter().take(limit).map(String::as_str).collect();
    let more = items.len().saturating_sub(limit);
    if more > 0 {
        format!("{} (+{more} more)", shown.join(", "))
    } else {
        shown.join(", ")
    }
}

/// The lines of one finding, without its header. When `sanitize` is true, each untrusted
/// field is sanitized before being joined so an incomplete escape sequence in one field
/// cannot swallow later fields on the same line.
fn finding_body(finding: &Finding, sanitize: bool) -> Vec<String> {
    let clean = |s: &str| {
        if sanitize {
            sanitize_inline(s)
        } else {
            s.to_string()
        }
    };
    let clean_list = |items: &[String]| {
        if sanitize {
            items
                .iter()
                .map(|s| sanitize_inline(s))
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            items.join(", ")
        }
    };
    let mut lines = vec![];
    match finding {
        Finding::InputGap {
            survivors,
            survivor_count,
            add_tests,
            observed,
            tests,
            verified,
            ..
        } => {
            let more = survivor_count.saturating_sub(survivors.len() as u128);
            let more = if more > 0 {
                format!(" (+{more} more)")
            } else {
                String::new()
            };
            let note = if *verified {
                "re-run: tests pass"
            } else {
                "from the trace, not re-run"
            };
            lines.push(format!(
                "passes every test as: {}{more}  [{note}]",
                clean_list(survivors)
            ));
            lines.extend(observed.iter().map(|s| clean(s)));
            if !tests.is_empty() {
                let shown_tests: Vec<String> = tests.iter().map(|t| clean(t)).collect();
                lines.push(format!("reached by: {}", list(&shown_tests, 5)));
            }
            if let Some(eq) = finding.likely_equivalent() {
                lines.push(format!("likely equivalent: {}", clean(&eq.reason)));
                lines.push(format!("suppress with: {}", clean(&eq.ignore_comment)));
            } else {
                lines.extend(
                    add_tests
                        .iter()
                        .map(|test| format!("add a test with {}", clean(test))),
                );
            }
        }
        Finding::AssertionGap {
            survivors,
            tests,
            effects,
            effects_of,
            effects_missing,
            witness,
            likely_equivalent,
            ..
        } => {
            lines.push(format!("passes every test as: {}", clean_list(survivors)));
            let shown_tests: Vec<String> = tests.iter().map(|t| clean(t)).collect();
            lines.push(format!(
                "these tests run the changed code and still pass: {}",
                list(&shown_tests, 5)
            ));
            if let Some(eq) = likely_equivalent {
                lines.push(format!("likely equivalent: {}", clean(&eq.reason)));
                lines.push(format!("suppress with: {}", clean(&eq.ignore_comment)));
            } else if effects.is_empty() {
                if let Some(reason) = effects_missing {
                    lines.push(format!(
                        "what the mutant changes is not known: {}",
                        reason.describe()
                    ));
                }
                lines.push("add an assertion on what this code is responsible for".to_string());
            } else {
                // Which of several mutants was followed, so that what is said of "the
                // mutant" below can be tried.
                if let (Some(followed), true) = (effects_of, survivors.len() > 1) {
                    lines.push(format!(
                        "followed one of them through the tests: {}",
                        clean(followed)
                    ));
                }
                lines.extend(effects.iter().map(|s| clean(s)));
            }
            if let Some(witness) = witness {
                lines.extend(witness_lines(witness, sanitize));
            }
        }
        Finding::Survivor {
            survivors,
            change_since: Some(revision),
            ..
        } => {
            lines.push(format!("passes every test {}", clean_list(survivors)));
            lines.push(format!(
                "no test tells this change from the code as it was at {}: add one that fails without it",
                clean(short_revision(revision))
            ));
        }
        Finding::Survivor {
            survivors,
            witness,
            advice,
            likely_equivalent,
            ..
        } => {
            lines.push(format!("passes every test as: {}", clean_list(survivors)));
            if let Some(eq) = likely_equivalent {
                lines.push(format!("likely equivalent: {}", clean(&eq.reason)));
                lines.push(format!("suppress with: {}", clean(&eq.ignore_comment)));
            } else if let Some(witness) = witness {
                lines.extend(witness_lines(witness, sanitize));
            } else if let Some(advice) = advice {
                lines.push(clean(advice));
            } else {
                lines.push(
                    "built on its own, where nothing can be recorded: either no test runs this code, or one does and does not check what it gives"
                        .to_string(),
                );
            }
        }
    }
    lines
}

fn witness_lines(witness: &VerifiedWitness, sanitize: bool) -> Vec<String> {
    let clean = |s: &str| {
        if sanitize {
            sanitize_inline(s)
        } else {
            s.to_string()
        }
    };
    let call = clean(&witness.call);
    let orig = clean(&witness.original);
    let mut_val = clean(&witness.mutant);
    let assertion = clean(&witness.assertion);
    if let Some(test) = &witness.in_test {
        let test = clean(test);
        // The test may make the call more than once, with another result each time.
        let place = witness
            .in_test_line
            .zip(witness.in_test_column)
            .map(|(line, column)| format!("line {line}, column {column}"));
        let (on, of) = place.map_or_else(
            || (String::new(), "that call".to_string()),
            |place| (format!(" at {place}"), format!("the call at {place}")),
        );
        return vec![
            format!(
                "verified on {} where {} calls it{on}: original returned {orig}, mutant returned {mut_val}",
                code_span(&call),
                code_span(&test)
            ),
            format!(
                "in {}, compare the result of {of} with this value: {}",
                code_span(&test),
                code_span(&assertion)
            ),
        ];
    }
    let mut lines = vec![format!(
        "verified on {}: original returned {orig}, mutant returned {mut_val}",
        code_span(&call)
    )];
    if let Some(killed) = witness.individually_killed {
        lines.push(format!(
            "the selected tests detected all {killed} component changes in isolation"
        ));
    }
    lines.extend(witness.guidance.iter().map(|s| clean(s)));
    lines.push(format!("add a test with {}", code_span(&assertion)));
    lines
}

fn finding_parts(finding: &Finding) -> (&'static str, &Location) {
    match finding {
        Finding::InputGap { at, .. } => ("INPUT GAP", at),
        Finding::AssertionGap { at, .. } => ("ASSERTION GAP", at),
        Finding::Survivor {
            at,
            change_since: Some(_),
            ..
        } => ("UNTESTED CHANGE", at),
        Finding::Survivor { at, .. } => ("SURVIVOR", at),
    }
}

/// Strips 7-bit and 8-bit ANSI/VT terminal escape sequences (CSI, OSC, DCS, SOS, PM, APC,
/// and nF/Fp/Fe ESC sequences), C0/C1/DEL control characters, and Unicode bidirectional
/// override/isolate controls from untrusted project text before writing to a terminal.
/// When `preserve_newlines` is false, `\n`, `\r`, and `\t` are collapsed to spaces so
/// untrusted fields cannot forge new lines in text reports.
fn sanitize_terminal_text(text: &str, preserve_newlines: bool) -> String {
    fn consume_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
        while let Some(&next) = chars.peek() {
            if next == '`' {
                // A backtick is left in the text, whatever it would end: see below.
                break;
            } else if (' '..='?').contains(&next) {
                chars.next();
            } else if ('@'..='~').contains(&next) {
                chars.next();
                break;
            } else {
                // Incomplete/malformed CSI: stop before consuming unrelated text or newlines.
                break;
            }
        }
    }
    fn consume_st_terminated(
        chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
        allow_bel: bool,
    ) {
        while let Some(&next) = chars.peek() {
            if next == '`' {
                break;
            }
            chars.next();
            if (allow_bel && next == '\x07') || next == '\u{009c}' {
                break;
            }
            if next == '\x1b' && chars.peek() == Some(&'\\') {
                chars.next();
                break;
            }
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    // Whether something was removed since the last character kept. A code span's fence
    // is chosen before its text is sanitized here, so removing must not change the runs
    // of backticks: no backtick is removed (the escape sequences stop before one), and
    // where removing would join two backticks, U+FFFD stands in for what was removed.
    let mut removed = false;
    while let Some(ch) = chars.next() {
        if ch == '`' && removed && out.ends_with('`') {
            out.push('\u{fffd}');
        }
        removed = true;
        if ch == '\x1b' {
            match chars.peek().copied() {
                // 7-bit CSI: ESC [ <param/interm 0x20-0x3F>* <final 0x40-0x7E>
                Some('[') => {
                    chars.next();
                    consume_csi(&mut chars);
                }
                // 7-bit OSC: ESC ] ... (BEL | ESC \ | C1 ST)
                Some(']') => {
                    chars.next();
                    consume_st_terminated(&mut chars, true);
                }
                // 7-bit DCS / SOS / PM / APC: ESC (P | X | ^ | _) ... (ESC \ | C1 ST)
                Some('P' | 'X' | '^' | '_') => {
                    chars.next();
                    consume_st_terminated(&mut chars, false);
                }
                // nF sequences (e.g., ESC ( B charset designation): 0x20-0x2F intermediates + 0x30-0x7E final.
                Some(next) if (' '..='/').contains(&next) => {
                    while let Some(&c) = chars.peek() {
                        if (' '..='/').contains(&c) {
                            chars.next();
                        } else if ('0'..='~').contains(&c) && c != '`' {
                            chars.next();
                            break;
                        } else {
                            break;
                        }
                    }
                }
                // Single-final ESC sequence (e.g., ESC c, ESC 7, ESC =).
                Some(next) if ('0'..='~').contains(&next) && next != '`' => {
                    chars.next();
                }
                _ => {}
            }
            continue;
        }
        // 8-bit C1 CSI (\u{009B}), OSC (\u{009D}), DCS (\u{0090}), SOS (\u{0098}), PM (\u{009E}), APC (\u{009F}).
        if ch == '\u{009b}' {
            consume_csi(&mut chars);
            continue;
        }
        if ch == '\u{009d}' {
            consume_st_terminated(&mut chars, true);
            continue;
        }
        if matches!(ch, '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}') {
            consume_st_terminated(&mut chars, false);
            continue;
        }
        // Unicode BiDi override/isolate controls (Trojan Source / terminal spoofing).
        if matches!(
            ch,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        ) {
            continue;
        }
        if ch == '\n' && preserve_newlines {
            out.push('\n');
            continue;
        }
        if matches!(ch, '\n' | '\r' | '\t') {
            out.push(' ');
            continue;
        }
        if ch.is_control() {
            continue;
        }
        removed = false;
        out.push(ch);
    }
    out
}

/// Sanitizes an untrusted single-line string for terminal output (no escape sequences, no
/// control characters, no injected line breaks).
#[doc(hidden)]
pub fn sanitize_inline(text: &str) -> String {
    sanitize_terminal_text(text, false)
}

/// Sanitizes multi-line terminal output while preserving intentional `\n` line breaks.
#[doc(hidden)]
pub fn sanitize_terminal(text: &str) -> String {
    sanitize_terminal_text(text, true)
}

fn active_scope_filters(analysis: &Analysis) -> Vec<String> {
    let mut filters = Vec::new();
    if let Some(rev) = &analysis.since {
        filters.push(format!("--since {}", sanitize_inline(rev)));
    }
    if !analysis.lines.is_empty() {
        filters.push("--lines".to_string());
    }
    if !analysis.exclude_files.is_empty() {
        filters.push("--exclude-file".to_string());
    }
    if let Some(shard) = &analysis.shard {
        filters.push(format!("--shard {}/{}", shard.index, shard.count));
    }
    for (option, rules) in [
        ("--rule", &analysis.rules),
        ("--exclude-rule", &analysis.exclude_rules),
    ] {
        if !rules.is_empty() {
            // As they are to be given again: an option takes one name.
            let given: Vec<String> = (rules.iter())
                .map(|rule| format!("{option} {rule}"))
                .collect();
            filters.push(given.join(" "));
        }
    }
    filters
}

/// Human-readable text note explaining why zero mutation sites or `--list` source
/// candidates were found.
pub fn empty_sites_note(report: &Report, list_mode: bool) -> String {
    let subject = if list_mode {
        "source candidates"
    } else {
        "mutation sites"
    };
    let filters = active_scope_filters(&report.analysis);
    if !report.skipped.is_empty() {
        if !filters.is_empty() {
            format!(
                "(no {subject} found under active scope ({}); some files or sites were skipped, see skipped entries in --json)",
                filters.join(", ")
            )
        } else {
            format!("(no {subject} found; see skipped entries in --json)")
        }
    } else if !filters.is_empty() {
        format!(
            "(no {subject} matched the active scope: {})",
            filters.join(", ")
        )
    } else if list_mode {
        "(no mutable Rust source candidates found in this package's targets)".to_string()
    } else {
        "(no mutable Rust sites found in this package's targets)".to_string()
    }
}

/// Streams `--list` output in human-readable text format to `out`.
pub fn write_list_text(report: &Report, mut out: impl std::io::Write) -> std::io::Result<()> {
    let Some(mutants) = &report.mutants else {
        return Ok(());
    };
    writeln!(
        out,
        "{}: {} source candidates",
        sanitize_inline(&report.package),
        mutants.len()
    )?;
    if mutants.is_empty() {
        writeln!(out, "{}", empty_sites_note(report, true))?;
        return Ok(());
    }
    for candidate in mutants {
        let edit = &candidate.edits[0];
        writeln!(
            out,
            "{}:{}:{}: {} -> {}",
            sanitize_inline(&edit.file),
            edit.line,
            edit.column,
            sanitize_inline(&candidate.what),
            sanitize_inline(&candidate.into)
        )?;
    }
    Ok(())
}

/// Renders `--list` output in human-readable text format.
pub fn render_list_text(report: &Report) -> String {
    let mut buf = Vec::new();
    let _ = write_list_text(report, &mut buf);
    String::from_utf8(buf).expect("render_list_text writes valid UTF-8")
}

fn render_exclusions(report: &Report, out: &mut String) {
    const LIMIT: usize = 5;
    let snippet = |s: &str| sanitize_inline(&one_line(s));
    for rejected in report.unviable_edits.iter().take(LIMIT) {
        let edit = &rejected.edit;
        let detail = rejected
            .diagnostic
            .as_deref()
            .map(|s| format!(" — {}", snippet(s)))
            .unwrap_or_default();
        let into = if edit.replacement.trim().is_empty() {
            "(delete)".to_owned()
        } else {
            code_span(&snippet(&edit.replacement))
        };
        out.push_str(&format!(
            "  {}:{}:{}: {} -> {into} (source edit did not compile){detail}\n",
            sanitize_inline(&edit.file),
            edit.line,
            edit.column,
            code_span(&snippet(&edit.before))
        ));
    }
    // Changes not evaluated already have their own section below.
    let entries = report
        .skipped
        .iter()
        .filter(|s| s.reason != SkipReason::ChangeNotEvaluated);
    let count = entries.clone().count();
    let compile = |s: &&SkippedSite| {
        matches!(
            s.reason,
            SkipReason::ProbeCompileError | SkipReason::ProbeReplacedBySourceRebuild
        )
    };
    let ordered = entries
        .clone()
        .filter(|s| s.reason == SkipReason::ProbeCompileError)
        .chain(
            entries
                .clone()
                .filter(|s| s.reason == SkipReason::ProbeReplacedBySourceRebuild),
        )
        .chain(
            entries
                .clone()
                .filter(|s| !compile(s) && s.reason != SkipReason::SourceNotBuilt),
        )
        // Nothing can be done about these, and their files are named in the summary.
        .chain(entries.filter(|s| s.reason == SkipReason::SourceNotBuilt));
    for skip in ordered.take(LIMIT) {
        let at = &skip.at;
        out.push_str(&format!(
            "  {}:{}:{}: {} ({})",
            sanitize_inline(&at.file),
            at.line,
            at.column,
            snippet(&at.code),
            skip.reason.as_str()
        ));
        if let Some(detail) = skip.diagnostic.as_deref().filter(|s| !s.is_empty()) {
            // Leave room for both the switch description and the error code.
            let detail = sanitize_inline(detail);
            let mut chars = detail.chars();
            out.push_str(" — ");
            out.extend(chars.by_ref().take(240));
            if chars.next().is_some() {
                out.push_str("...");
            }
        }
        out.push('\n');
    }
    let more = count.saturating_sub(LIMIT) + report.unviable_edits.len().saturating_sub(LIMIT);
    if more > 0 {
        out.push_str(&format!("  ({more} more in --json)\n"));
    }
}

/// The files with code that this build leaves out, `name` around each; `None` without any.
fn left_out_note(report: &Report, name: impl Fn(&str) -> String) -> Option<String> {
    const FILES: usize = 5;
    let by_file = report.left_out_by_file();
    let sites: usize = by_file.iter().map(|(_, count)| count).sum();
    let named: Vec<String> = by_file
        .iter()
        .map(|(file, count)| {
            let noun = if *count == 1 { "site" } else { "sites" };
            format!("{} ({count} {noun})", name(file))
        })
        .collect();
    (sites > 0).then(|| {
        format!(
            "{sites} {} not part of this build (a `cfg` or a feature that is off, or a file of another target): {}",
            if sites == 1 { "site is" } else { "sites are" },
            list(&named, FILES)
        )
    })
}

pub fn render_text(report: &Report, show_unreached: bool) -> String {
    let mut out = String::new();
    let mut previous: Option<(&str, usize)> = None;
    for finding in &report.findings {
        let (kind, at) = finding_parts(finding);
        // Findings on one line are usually one thought (a chain of conditions): they are
        // printed as one block.
        let same_line = previous == Some((at.file.as_str(), at.line));
        if same_line {
            out.push_str(&format!(
                "  + {kind}  column {}\n    {}\n",
                at.column,
                sanitize_inline(&at.code)
            ));
        } else {
            if previous.is_some() {
                out.push('\n');
            }
            out.push_str(&format!(
                "{kind}  {}:{}:{}\n    {}\n",
                sanitize_inline(&at.file),
                at.line,
                at.column,
                sanitize_inline(&at.code)
            ));
        }
        for line in finding_body(finding, true) {
            out.push_str(&format!("  {line}\n"));
        }
        if !at.id.is_empty() {
            out.push_str(&format!("  id: {}\n", sanitize_inline(&at.id)));
        }
        if report.is_weakened(at) {
            out.push_str(&format!(
                "  the tests as they were at {} found this out: a change to the tests lets it through\n",
                sanitize_inline(short_revision(
                    report.analysis.since.as_deref().unwrap_or("the revision")
                ))
            ));
        }
        previous = Some((at.file.as_str(), at.line));
    }
    if previous.is_some() {
        out.push('\n');
    }
    if show_unreached {
        for at in &report.unreached {
            out.push_str(&format!(
                "UNREACHED  {}:{}:{}\n    {}\n\n",
                sanitize_inline(&at.file),
                at.line,
                at.column,
                sanitize_inline(&at.code)
            ));
        }
    }
    for at in &report.unstable {
        out.push_str(&format!(
            "UNSTABLE  {}:{}:{}\n    {}\n  the trace predicted a survivor but the re-run failed: the tests are not deterministic, or do something the trace cannot see\n\n",
            sanitize_inline(&at.file),
            at.line,
            at.column,
            sanitize_inline(&at.code)
        ));
    }
    let input = report
        .findings
        .iter()
        .filter(|f| matches!(f, Finding::InputGap { .. }))
        .count();
    let assertion = report
        .findings
        .iter()
        .filter(|f| matches!(f, Finding::AssertionGap { .. }))
        .count();
    let unexplained = report.findings.len() - input - assertion;
    // A mutant stopped by the time limit costs the limit: worth knowing when a run is slow.
    let by_time_limit = if report.mutants_timed_out > 0 {
        format!(", {} of them by the time limit", report.mutants_timed_out)
    } else {
        String::new()
    };
    out.push_str(&format!(
        "{}: {} sites, {} input gaps, {} assertion gaps, {} mutants run ({} killed{by_time_limit}), {} sites unreached",
        sanitize_inline(&report.package),
        report.sites,
        input,
        assertion,
        report.mutants_run,
        report.mutants_killed,
        report.unreached.len()
    ));
    if unexplained > 0 {
        out.push_str(&format!(
            ", {unexplained} survivors of mutants built on their own"
        ));
    }
    let likely_equivalent = report.likely_equivalent_count();
    if likely_equivalent > 0 {
        out.push_str(&format!(" ({likely_equivalent} likely-equivalent)"));
    }
    if !report.timeout_rechecks.is_empty() {
        let rechecks = &report.timeout_rechecks;
        out.push_str(&format!(
            ", {} parallel timeouts ({} confirmed, {} recovered, {} unconfirmed)",
            rechecks.first_pass, rechecks.confirmed, rechecks.recovered, rechecks.unconfirmed
        ));
    }
    if report.suppressed > 0 {
        out.push_str(&format!(", {} findings suppressed", report.suppressed));
    }
    if report.checkpoint_reused > 0 {
        out.push_str(&format!(
            ", {} reused from checkpoint",
            report.checkpoint_reused
        ));
    }
    if report.skipped_sites > 0 {
        out.push_str(&format!(
            ", {} sites skipped (probe did not compile)",
            report.skipped_sites
        ));
    }
    if report.unviable_mutants > 0 {
        out.push_str(&format!(
            ", {} mutants left out (they do not compile)",
            report.unviable_mutants
        ));
    }
    out.push('\n');
    if let Some(audit) = &report.audit {
        out.push_str(&format!(
            "audit: {} of {} surviving mutants run against all tests, {} failed one they had not been run against",
            audit.sampled,
            audit.survivors,
            audit.disagreements.len()
        ));
        if audit.not_audited > 0 {
            out.push_str(&format!(", {} could not be judged", audit.not_audited));
        }
        out.push('\n');
        for at in &audit.disagreements {
            out.push_str(&format!(
                "  {}:{}:{}  {}\n",
                sanitize_inline(&at.file),
                at.line,
                at.column,
                sanitize_inline(&at.code)
            ));
        }
        if audit.rebuilt > 0 {
            out.push_str(&format!(
                "audit: {} mutants chosen to be built from the source as well: {} compared, {} with another result than as a probe, {} that could not be compared\n",
                audit.rebuilt,
                audit.compared,
                audit.source_disagreements.len(),
                audit.not_compared
            ));
        }
        for differs in &audit.source_disagreements {
            out.push_str(&format!(
                "  {}:{}:{}  {}\n",
                sanitize_inline(&differs.at.file),
                differs.at.line,
                differs.at.column,
                sanitize_inline(&source_disagreement_phrase(differs))
            ));
        }
        if audit.trace_rerun_incomplete {
            out.push_str("audit: trace rerun interrupted before completion\n");
        } else if audit.trace_differences.is_empty() {
            out.push_str("audit: recorded once more, the tests did the same\n");
        }
        for binary in &audit.trace_differences {
            let name = sanitize_inline(&binary.binary);
            if binary.rerun_failed && binary.records == 0 {
                out.push_str(&format!("audit: recorded once more, {} did not pass: its tests do not always do the same\n", code_span(&name)));
            } else if binary.rerun_failed {
                out.push_str(&format!("audit: recorded once more, {} did not pass and differs in {} records: its tests do not always do the same\n", code_span(&name), binary.records));
            } else {
                out.push_str(&format!("audit: recorded once more, {} differs in {} records: its tests do not always do the same\n", code_span(&name), binary.records));
            }
        }
    }
    if let Some(note) = left_out_note(report, sanitize_inline) {
        out.push_str(&format!("({note})\n"));
    }
    if report.mutants_not_compiled > 0 {
        out.push_str(&format!(
            "({} mutants not evaluated: their code is not part of this build (a `cfg` or a feature that is off, or a file of another target); other --features may build it)\n",
            report.mutants_not_compiled
        ));
    }
    let not_evaluated = report
        .mutants_not_evaluated
        .saturating_sub(report.mutants_not_compiled)
        .saturating_sub(report.unevaluated_changes().count());
    if not_evaluated > 0 {
        if report.interrupted {
            out.push_str(&format!(
                "({not_evaluated} mutants not evaluated: interrupted before completion)\n"
            ));
        } else {
            out.push_str(&format!(
                "({not_evaluated} mutants not evaluated: a range that ends at the largest value of its type cannot be made to include it, or a run that could not be judged)\n"
            ));
        }
    } else if report.interrupted {
        out.push_str("(interrupted before completion: results above are partial)\n");
    }
    if report.external_sigkills > 0 {
        out.push_str(&format!(
            "(Mutant or witness runs left unevaluated by external SIGKILL: {})\n",
            report.external_sigkills
        ));
    }
    if report.failed_builds > 0 {
        out.push_str(&format!(
            "({}: stopped at its time limit, killed, failed in cargo, or answered with an earlier compilation after the retry; what it was to evaluate is not evaluated, and the run cannot pass)\n",
            failed_builds_phrase(report.failed_builds)
        ));
    }
    if report.mutants_not_built > 0 {
        out.push_str(&format!(
            "({} more mutants need a build of their own: --rebuild runs them)\n",
            report.mutants_not_built
        ));
    }
    render_exclusions(report, &mut out);
    if report.unevaluated_changes().next().is_some() {
        out.push_str(
            "Changes not evaluated (the run cannot pass while they are not; --exclude-file leaves out a file that is not part of the build):\n",
        );
        for entry in report.unevaluated_changes() {
            out.push_str(&format!(
                "  {}: not evaluated",
                sanitize_inline(&entry.at.file)
            ));
            if let Some(why) = &entry.diagnostic {
                out.push_str(&format!(": {}", sanitize_inline(why)));
            }
            out.push('\n');
        }
    }
    if let Some(note) = unreported_survivors_note(&report.survivor_breakdown) {
        out.push_str(&format!("({note})\n"));
    }
    if report.suppressed > 0
        && let Some(baseline) = &report.baseline
    {
        out.push_str(&format!(
            "(baseline: {} for package `{}`)\n",
            sanitize_inline(&baseline.display().to_string()),
            sanitize_inline(&report.package)
        ));
    }
    if let Some(wc) = &report.weakened_checks {
        let (scoped_sites, scoped_findings, scoped_run, scoped_killed) =
            scoped_breakdown(report, wc);
        out.push_str(&format!(
            "(scoped changes: {scoped_sites} sites, {scoped_findings} findings, {scoped_run} mutants run ({scoped_killed} killed); weakened-test checks: {})\n",
            format_weakened_checks_summary(wc)
        ));
    }
    if !report.unassessed_test_changes.is_empty() {
        let files: Vec<String> = report
            .unassessed_test_changes
            .iter()
            .map(|f| sanitize_inline(f))
            .collect();
        out.push_str(&format!(
            "(note: integration test changes in {} are not evaluated for test weakening under `--since`; run `cargo tmt -p {}` for a full package analysis)\n",
            files.join(", "),
            sanitize_inline(&report.package)
        ));
    }
    if report.evaluation == Some(Evaluation::Partial) {
        out.push_str(&format!(
            "(partial evaluation: {})\n",
            partial_evaluation_reason(report)
        ));
    }
    if report.evaluation == Some(Evaluation::NoSites) {
        out.push_str(&empty_sites_note(report, false));
        out.push('\n');
    }
    if report.evaluation == Some(Evaluation::NoMutantsExecuted) {
        if report.unreached.is_empty()
            && report.mutants_not_evaluated == report.mutants_not_compiled
            && report.mutants_not_built == 0
            && (report.unviable_mutants > 0
                || report.skipped_sites > 0
                || !report.left_out_by_file().is_empty())
        {
            out.push_str("No mutants executed. See any skipped entries in --json.\n");
        } else {
            out.push_str("No mutants executed. See any skipped entries in --json. For a subprocess that clears the probe environment, try --source-only.\n");
        }
    }
    if !report.unreached_files.is_empty() {
        for file in &report.unreached_files {
            let count = report.unreached.iter().filter(|u| &u.file == file).count();
            if count > 0 {
                let noun = if count == 1 { "site" } else { "sites" };
                out.push_str(&format!(
                    "Unreached file: {} ({count} unreached {noun}; consider --exclude-file)\n",
                    sanitize_inline(file)
                ));
            }
        }
    }
    if !show_unreached && !report.unreached.is_empty() {
        out.push_str("(--show-unreached lists the code no test executes)\n");
    }
    sanitize_terminal(&out)
}

/// What a source rebuild audit found at one place, in the words every format uses.
fn source_disagreement_phrase(differs: &SourceDisagreement) -> String {
    format!(
        "{}: {} as a probe, {} built",
        differs.mutant, differs.as_probe, differs.built
    )
}

/// The surviving mutants that are neither findings nor suppressed, by why, in the
/// words every format uses; `None` when there are none.
fn unreported_survivors_note(breakdown: &SurvivorBreakdown) -> Option<String> {
    if breakdown.unreported() == 0 {
        return None;
    }
    let parts: Vec<String> = [
        (breakdown.redundant_constant, "redundant constant"),
        (
            breakdown.preexisting_unchanged,
            "preexisting in unchanged code",
        ),
        (
            breakdown.unchanged_not_compared,
            "in unchanged code (earlier tests could not be evaluated)",
        ),
        (breakdown.unconfirmed_gap, "from unconfirmed gaps"),
    ]
    .into_iter()
    .filter(|&(count, _)| count > 0)
    .map(|(count, why)| format!("{count} {why}"))
    .collect();
    Some(format!(
        "{} surviving mutants not reported as findings: {}",
        breakdown.unreported(),
        parts.join(", ")
    ))
}

fn scoped_breakdown(report: &Report, wc: &WeakenedChecks) -> (usize, usize, usize, usize) {
    let scoped_sites = report.sites.saturating_sub(wc.sites);
    let scoped_findings = report
        .findings
        .iter()
        .filter(|f| !report.is_weakened(f.at()))
        .count();
    let scoped_run = report.mutants_run.saturating_sub(wc.evaluated);
    let scoped_killed = report.mutants_killed.saturating_sub(wc.killed);
    (scoped_sites, scoped_findings, scoped_run, scoped_killed)
}

fn format_weakened_checks_summary(wc: &WeakenedChecks) -> String {
    let narrowing = wc.narrowed_to_changed_fns.then(|| {
        let sites = wc.narrowed_out_sites;
        let mutants = wc.narrowed_out_mutants;
        let note = "narrowed to changed test functions";
        if sites == 0 && mutants == 0 {
            return note.to_string();
        }
        let site = if sites == 1 { "site" } else { "sites" };
        let mutant = if mutants == 1 { "mutant" } else { "mutants" };
        format!("{note}, {sites} {site} and {mutants} {mutant} excluded")
    });
    if let Some(reason) = wc.skipped_reason {
        let (head, skipped_noun) = match reason {
            WeakenedSkipReason::Disabled => ("skipped (--no-weakened-tests", "skipped"),
            WeakenedSkipReason::SourceOnly => ("skipped (--source-only mode", "skipped"),
            WeakenedSkipReason::IncompatiblePreviousTests => (
                "skipped (earlier tests did not pass against current code",
                "skipped",
            ),
            WeakenedSkipReason::NoMatchingPreviousTests => (
                "skipped (no earlier tests matched the active test filter",
                "skipped",
            ),
            WeakenedSkipReason::PreviousTestsFailed => (
                "incomplete (earlier tests failed despite no production changes",
                "not evaluated",
            ),
            WeakenedSkipReason::PreviousTestsTimedOut => {
                ("incomplete (earlier tests timed out", "not evaluated")
            }
            WeakenedSkipReason::PreviousTestsUnable => (
                "incomplete (earlier tests could not be run",
                "not evaluated",
            ),
            WeakenedSkipReason::Capped => ("capped (weakened-test limit reached", "skipped"),
        };
        let mut details = Vec::new();
        details.extend(narrowing);
        if wc.evaluated > 0 {
            if wc.killed > 0 {
                details.push(format!("{} evaluated ({} killed)", wc.evaluated, wc.killed));
            } else {
                details.push(format!("{} evaluated", wc.evaluated));
            }
        }
        if wc.weakened > 0 {
            details.push(format!("{} weakened", wc.weakened));
        }
        if wc.suppressed > 0 {
            details.push(format!("{} suppressed", wc.suppressed));
        }
        if wc.incomplete > 0 {
            details.push(format!("{} incomplete", wc.incomplete));
        }
        if wc.pending_comparison > 0 {
            details.push(format!("{} pending comparison", wc.pending_comparison));
        }
        if wc.not_evaluated > 0 {
            details.push(format!("{} {skipped_noun}", wc.not_evaluated));
        }
        return if details.is_empty() {
            format!("{head})")
        } else {
            format!("{head}; {})", details.join(", "))
        };
    }
    let mut parts = vec![
        format!("{} killed", wc.killed),
        format!("{} weakened", wc.weakened),
    ];
    if wc.suppressed > 0 {
        parts.push(format!("{} suppressed", wc.suppressed));
    }
    if wc.incomplete > 0 {
        parts.push(format!("{} incomplete", wc.incomplete));
    }
    if wc.pending_comparison > 0 {
        parts.push(format!("{} pending comparison", wc.pending_comparison));
    }
    if wc.not_evaluated > 0 {
        parts.push(format!("{} not evaluated", wc.not_evaluated));
    }
    parts.extend(narrowing);
    format!(
        "{} sites, {} evaluated ({})",
        wc.sites,
        wc.evaluated,
        parts.join(", ")
    )
}

fn finding_counts(report: &Report) -> (usize, usize, usize) {
    let input = report
        .findings
        .iter()
        .filter(|f| matches!(f, Finding::InputGap { .. }))
        .count();
    let assertion = report
        .findings
        .iter()
        .filter(|f| matches!(f, Finding::AssertionGap { .. }))
        .count();
    let survivors = report.findings.len() - input - assertion;
    (input, assertion, survivors)
}

/// Project text as a Markdown code span that it cannot leave: the span is delimited by
/// a run of backticks one longer than any run in the text (CommonMark 6.1).
fn md_code(text: &str) -> String {
    code_span(&sanitize_inline(text))
}

/// `code` as a code span that holds it whole, in Markdown and to the eye in text: the
/// fence is one backtick longer than the longest run of backticks inside, and a space
/// pads the text where it starts or ends with a backtick (or with a space at both ends,
/// which CommonMark would strip). Every producer that shows source text as code goes
/// through this, so that a backtick in the source cannot end the span early.
pub fn code_span(code: &str) -> String {
    if code.is_empty() {
        // Two backticks with nothing between them are not a span, and would be left
        // free to pair with a later run.
        return "` `".to_string();
    }
    let max_run = code.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(max_run + 1);
    let padded = code.starts_with('`')
        || code.ends_with('`')
        || (code.starts_with(' ') && code.ends_with(' ') && !code.chars().all(|c| c == ' '));
    if padded {
        format!("{fence} {code} {fence}")
    } else {
        format!("{fence}{code}{fence}")
    }
}

/// What someone typed (an option, a key of the configuration, a path) as a code span on one
/// line, without anything that a terminal would act on.
pub(crate) fn quoted(text: &str) -> String {
    code_span(&one_line(&sanitize_inline(text)))
}

/// A table cell. GFM cuts a row at its pipes before it reads code spans, so each pipe
/// is escaped, and escaped in a way that holds however the backslashes before it are
/// read: in pairs from the left, or by the one character before the pipe. An odd number
/// of them satisfies both, so a backslash is added only where the number is even. (Where
/// it is already odd the cell shows one backslash fewer than the source has.)
fn md_table_cell(text: &str) -> String {
    let clean = sanitize_inline(text);
    let mut out = String::with_capacity(clean.len() + 4);
    let mut backslashes = 0usize;
    for ch in clean.chars() {
        if ch == '|' && backslashes.is_multiple_of(2) {
            out.push('\\');
        }
        backslashes = if ch == '\\' { backslashes + 1 } else { 0 };
        out.push(ch);
    }
    out
}

/// A line of report prose as inline Markdown in which nothing but its code spans is
/// markup.
///
/// The lines of a finding are sentences of the tool's with project text set in
/// backticks (`describe` and the witness lines write them so), and that text is what a
/// pull request's author controls: a backtick in a string literal ends the span early
/// and leaves the rest of the literal outside it. So the line is read the way
/// CommonMark reads it (a run of N backticks opens a span that the next run of exactly
/// N closes), the spans are kept, and everything outside them is escaped: HTML, links
/// and images, emphasis, table pipes, stray backticks, and what would open a block at
/// the start of the line.
///
/// Escaping cannot stop a renderer from linking a bare URL or notifying an `@name`
/// (GitHub does both after it has read the Markdown). A line with either outside its
/// spans is therefore given whole as one code span.
fn md_text(text: &str) -> String {
    let clean = sanitize_inline(text);
    let chars: Vec<char> = clean.trim_start().chars().collect();
    let mut out = String::with_capacity(chars.len() + 8);
    let mut outside = String::new();
    let mut links = false;
    let flush = |outside: &mut String, out: &mut String, links: &mut bool| {
        let lower = outside.to_ascii_lowercase();
        *links |= lower.contains('@') || lower.contains("://") || lower.contains("www.");
        let at_start = out.is_empty();
        let digits = outside.chars().take_while(char::is_ascii_digit).count();
        for (idx, ch) in outside.chars().enumerate() {
            match ch {
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '&' => out.push_str("&amp;"),
                '\\' | '`' | '*' | '_' | '[' | ']' | '~' | '|' => {
                    out.push('\\');
                    out.push(ch);
                }
                // A heading, a nested list, or a rule under the line before.
                '#' | '+' | '-' | '=' if at_start && idx == 0 => {
                    out.push('\\');
                    out.push(ch);
                }
                // An ordered list.
                '.' | ')' if at_start && digits > 0 && idx == digits => {
                    out.push('\\');
                    out.push(ch);
                }
                _ => out.push(ch),
            }
        }
        outside.clear();
    };
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '`' {
            outside.push(chars[i]);
            i += 1;
            continue;
        }
        let run = chars[i..].iter().take_while(|c| **c == '`').count();
        let mut j = i + run;
        let mut close = None;
        while j < chars.len() {
            if chars[j] == '`' {
                let len = chars[j..].iter().take_while(|c| **c == '`').count();
                if len == run {
                    close = Some(j + len);
                    break;
                }
                j += len;
            } else {
                j += 1;
            }
        }
        match close {
            Some(end) => {
                flush(&mut outside, &mut out, &mut links);
                out.extend(&chars[i..end]);
                i = end;
            }
            None => {
                // Nothing closes this run: its backticks are text.
                outside.extend(&chars[i..i + run]);
                i += run;
            }
        }
    }
    flush(&mut outside, &mut out, &mut links);
    if links {
        return md_code(clean.trim());
    }
    out
}

/// Renders a single package report as GitHub-flavored Markdown.
///
/// Covers normal runs, `--list`, `--show-unreached`, `partial`/`no_sites`/`no_mutants_executed`,
/// `interrupted`, `unstable`, `audit`, `skipped`, and `unreached_files`, keeping every count
/// identical to [`render_text`] and JSON output.
pub fn render_markdown(report: &Report, show_unreached: bool) -> String {
    render_markdown_impl(report, show_unreached, false)
}

/// Renders a compact GitHub-flavored Markdown PR summary with detailed findings folded
/// inside `<details>` blocks.
pub fn render_markdown_summary(report: &Report, show_unreached: bool) -> String {
    render_markdown_impl(report, show_unreached, true)
}

fn partial_evaluation_reason(report: &Report) -> &'static str {
    let other_incomplete = report.interrupted
        || report.mutants_not_built > 0
        || report.mutants_not_evaluated > 0
        || report.failed_builds > 0
        || report.external_sigkills > 0
        || report.skipped_sites > 0
        || report.timeout_rechecks.unconfirmed > 0
        || report.survivor_breakdown.unchanged_not_compared > 0
        || report
            .weakened_checks
            .as_ref()
            .is_some_and(WeakenedChecks::is_incomplete)
        || report.has_unsettled_results()
        || report.skipped.iter().any(|entry| {
            matches!(
                entry.reason,
                SkipReason::UnparseableSource | SkipReason::ChangeNotEvaluated
            )
        });
    if report.analysis.source_only && report.mutants_timed_out > 0 && !other_incomplete {
        "some source-only mutants timed out"
    } else {
        "some mutants were not built or evaluated"
    }
}

fn render_markdown_impl(report: &Report, show_unreached: bool, compact: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Targeted Mutation Report: {}\n\n",
        md_code(&report.package)
    ));

    if report.interrupted {
        out.push_str(
            "> **Interrupted**: stopped early before completion; results below are partial.\n\n",
        );
    }
    if report.evaluation == Some(Evaluation::Partial) {
        out.push_str(&format!(
            "> **Partial evaluation**: {}.\n\n",
            partial_evaluation_reason(report)
        ));
    } else if report.evaluation == Some(Evaluation::NoSites) {
        let filters = active_scope_filters(&report.analysis);
        if !filters.is_empty() {
            let rendered: Vec<String> = filters.iter().map(|f| md_code(f)).collect();
            out.push_str(&format!(
                "> **No mutation sites** matched the active scope ({}).\n\n",
                rendered.join(", ")
            ));
        } else {
            out.push_str("> **No mutation sites** were found in this package's targets.\n\n");
        }
    } else if report.evaluation == Some(Evaluation::NoMutantsExecuted) {
        out.push_str("> **No mutants executed**: see skipped entries or try `--source-only`.\n\n");
    }
    if report.mutants.is_none() && report.unevaluated_changes().next().is_some() {
        out.push_str(
            "> **Changes not evaluated**: the run cannot pass while they are not (`--exclude-file` leaves out a file that is not part of the build).\n\n",
        );
        for entry in report.unevaluated_changes() {
            out.push_str(&format!("- {}: not evaluated", md_code(&entry.at.file)));
            if let Some(why) = &entry.diagnostic {
                out.push_str(&format!(": {}", md_text(why)));
            }
            out.push('\n');
        }
        out.push('\n');
    }

    if let Some(mutants) = &report.mutants {
        out.push_str(&format!(
            "**{}** source mutation candidate(s).\n\n",
            mutants.len()
        ));
        if mutants.is_empty() {
            let filters = active_scope_filters(&report.analysis);
            if !report.skipped.is_empty() {
                if !filters.is_empty() {
                    let rendered: Vec<String> = filters.iter().map(|f| md_code(f)).collect();
                    out.push_str(&format!(
                        "> No source candidates found under active scope ({}); some files or sites were skipped (see skipped entries in `--json`).\n\n",
                        rendered.join(", ")
                    ));
                } else {
                    out.push_str(
                        "> No source candidates found; see skipped entries in `--json`.\n\n",
                    );
                }
            } else if !filters.is_empty() {
                let rendered: Vec<String> = filters.iter().map(|f| md_code(f)).collect();
                out.push_str(&format!(
                    "> No source candidates matched the active scope ({}).\n\n",
                    rendered.join(", ")
                ));
            } else {
                out.push_str(
                    "> No mutable Rust source candidates were found in this package's targets.\n\n",
                );
            }
        } else {
            out.push_str("| Location | Original | Replacement | Mode |\n");
            out.push_str("| --- | --- | --- | --- |\n");
            for candidate in mutants {
                let edit = &candidate.edits[0];
                let loc = format!("{}:{}:{}", edit.file, edit.line, edit.column);
                let mode = if candidate.requires_rebuild {
                    "rebuild"
                } else {
                    "probe"
                };
                out.push_str(&format!(
                    "| {} | {} | {} | {mode} |\n",
                    md_table_cell(&md_code(&loc)),
                    md_table_cell(&md_code(&candidate.what)),
                    md_table_cell(&md_code(&candidate.into)),
                ));
            }
            out.push('\n');
        }
        if !report.skipped.is_empty() {
            out.push_str(&format!("## Skipped ({})\n\n", report.skipped.len()));
            for skip in &report.skipped {
                let loc = format!("{}:{}:{}", skip.at.file, skip.at.line, skip.at.column);
                let detail = skip
                    .diagnostic
                    .as_deref()
                    .map(|d| format!(" ({})", md_text(d)))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "- {} — {}{detail}\n",
                    md_code(&loc),
                    md_code(skip.reason.as_str())
                ));
            }
            out.push('\n');
        }
        return sanitize_terminal(&out);
    }

    let (input, assertion, unexplained) = finding_counts(report);
    let by_time_limit = if report.mutants_timed_out > 0 {
        format!(", {} by timeout", report.mutants_timed_out)
    } else {
        String::new()
    };
    out.push_str(&format!(
        "- **Sites**: {} ({} unreached)\n",
        report.sites,
        report.unreached.len()
    ));
    let likely_equivalent = report.likely_equivalent_count();
    let likely_suffix = if likely_equivalent > 0 {
        format!(", {likely_equivalent} likely-equivalent")
    } else {
        String::new()
    };
    out.push_str(&format!(
        "- **Findings**: {} total ({} input gaps, {} assertion gaps, {} survivors{likely_suffix})\n",
        report.findings.len(),
        input,
        assertion,
        unexplained
    ));
    out.push_str(&format!(
        "- **Mutants run**: {} ({} killed{by_time_limit}, {} survived)\n",
        report.mutants_run, report.mutants_killed, report.mutants_survived
    ));
    if let Some(wc) = &report.weakened_checks {
        let (scoped_sites, scoped_findings, scoped_run, scoped_killed) =
            scoped_breakdown(report, wc);
        out.push_str(&format!(
            "- **Scoped changes**: {scoped_sites} sites, {scoped_findings} findings, {scoped_run} mutants run ({scoped_killed} killed)\n"
        ));
        out.push_str(&format!(
            "- **Weakened-test checks**: {}\n",
            md_text(&format_weakened_checks_summary(wc))
        ));
    }
    if report.suppressed > 0 {
        let baseline = report
            .baseline
            .as_ref()
            .map(|path| format!(" (baseline {})", md_code(&path.display().to_string())))
            .unwrap_or_default();
        out.push_str(&format!(
            "- **Suppressed**: {}{baseline}\n",
            report.suppressed
        ));
    }
    if report.checkpoint_reused > 0 {
        out.push_str(&format!(
            "- **Checkpoint reused**: {}\n",
            report.checkpoint_reused
        ));
    }
    if !report.timeout_rechecks.is_empty() {
        let r = &report.timeout_rechecks;
        out.push_str(&format!(
            "- **Parallel timeouts**: {} ({} confirmed, {} recovered, {} unconfirmed)\n",
            r.first_pass, r.confirmed, r.recovered, r.unconfirmed
        ));
    }
    if report.skipped_sites > 0 {
        out.push_str(&format!(
            "- **Skipped sites**: {} (probe did not compile)\n",
            report.skipped_sites
        ));
    }
    if report.unviable_mutants > 0 {
        out.push_str(&format!(
            "- **Unviable mutants**: {} (did not compile)\n",
            report.unviable_mutants
        ));
    }
    out.push('\n');

    // Per-file summary table (counts strictly match the report totals).
    let mut by_file: std::collections::BTreeMap<&str, (usize, usize, usize, usize)> =
        std::collections::BTreeMap::new();
    for finding in &report.findings {
        let entry = by_file.entry(finding.at().file.as_str()).or_default();
        match finding {
            Finding::InputGap { .. } => entry.0 += 1,
            Finding::AssertionGap { .. } => entry.1 += 1,
            Finding::Survivor { .. } => entry.2 += 1,
        }
    }
    for u in &report.unreached {
        by_file.entry(u.file.as_str()).or_default().3 += 1;
    }
    if !by_file.is_empty() {
        out.push_str("## Summary by File\n\n");
        out.push_str("| File | Input Gaps | Assertion Gaps | Survivors | Unreached |\n");
        out.push_str("| --- | ---: | ---: | ---: | ---: |\n");
        for (file, (ig, ag, sv, un)) in &by_file {
            out.push_str(&format!(
                "| {} | {ig} | {ag} | {sv} | {un} |\n",
                md_table_cell(&md_code(file))
            ));
        }
        out.push('\n');
    }

    if !report.unreached_files.is_empty() {
        out.push_str("## Unreached Files\n\n");
        for file in &report.unreached_files {
            let count = report.unreached.iter().filter(|u| &u.file == file).count();
            if count > 0 {
                let noun = if count == 1 { "site" } else { "sites" };
                out.push_str(&format!(
                    "- {} ({count} unreached {noun}; consider `--exclude-file`)\n",
                    md_code(file)
                ));
            }
        }
        out.push('\n');
    }

    if !report.findings.is_empty() {
        if compact {
            out.push_str(&format!(
                "<details>\n<summary>Findings ({})</summary>\n\n",
                report.findings.len()
            ));
        } else {
            out.push_str(&format!("## Findings ({})\n\n", report.findings.len()));
        }
        for finding in &report.findings {
            let (kind, at) = finding_parts(finding);
            let loc = format!("{}:{}:{}", at.file, at.line, at.column);
            out.push_str(&format!("### {kind} — {}\n\n", md_code(&loc)));
            if !at.id.is_empty() {
                out.push_str(&format!("- **ID**: {}\n", md_code(&at.id)));
            }
            out.push_str(&format!("- **Code**: {}\n", md_code(&at.code)));
            for line in finding_body(finding, true) {
                out.push_str(&format!("- {}\n", md_text(&line)));
            }
            if report.is_weakened(at) {
                out.push_str(&format!(
                    "- **Weakened**: tests at {} caught this; a test change lets it through\n",
                    md_code(short_revision(
                        report.analysis.since.as_deref().unwrap_or("the revision")
                    ))
                ));
            }
            out.push('\n');
        }
        if compact {
            out.push_str("</details>\n\n");
        }
    }

    if show_unreached && !report.unreached.is_empty() {
        if compact {
            out.push_str(&format!(
                "<details>\n<summary>Unreached Sites ({})</summary>\n\n",
                report.unreached.len()
            ));
        } else {
            out.push_str(&format!(
                "## Unreached Sites ({})\n\n",
                report.unreached.len()
            ));
        }
        for at in &report.unreached {
            let loc = format!("{}:{}:{}", at.file, at.line, at.column);
            out.push_str(&format!("- {} — {}\n", md_code(&loc), md_code(&at.code)));
        }
        out.push('\n');
        if compact {
            out.push_str("</details>\n\n");
        }
    }

    if !report.unstable.is_empty() {
        out.push_str(&format!(
            "## Unstable Sites ({})\n\n",
            report.unstable.len()
        ));
        for at in &report.unstable {
            let loc = format!("{}:{}:{}", at.file, at.line, at.column);
            out.push_str(&format!(
                "- {} — {} (trace predicted a survivor but re-run failed)\n",
                md_code(&loc),
                md_code(&at.code)
            ));
        }
        out.push('\n');
    }

    if let Some(audit) = &report.audit {
        out.push_str("## Audit\n\n");
        out.push_str(&format!(
            "- Sampled {}/{} surviving mutants against all tests: {} disagreement(s)",
            audit.sampled,
            audit.survivors,
            audit.disagreements.len()
        ));
        if audit.not_audited > 0 {
            out.push_str(&format!(", {} could not be judged", audit.not_audited));
        }
        out.push('\n');
        for at in &audit.disagreements {
            let loc = format!("{}:{}:{}", at.file, at.line, at.column);
            out.push_str(&format!("  - {} — {}\n", md_code(&loc), md_code(&at.code)));
        }
        if audit.rebuilt > 0 {
            out.push_str(&format!(
                "- Source rebuild audit: {} chosen, {} compared, {} disagreement(s), {} not compared\n",
                audit.rebuilt,
                audit.compared,
                audit.source_disagreements.len(),
                audit.not_compared
            ));
        }
        for differs in &audit.source_disagreements {
            let loc = format!(
                "{}:{}:{}",
                differs.at.file, differs.at.line, differs.at.column
            );
            out.push_str(&format!(
                "  - {} — {}\n",
                md_code(&loc),
                md_text(&source_disagreement_phrase(differs))
            ));
        }
        if audit.trace_rerun_incomplete {
            out.push_str("- Trace rerun interrupted before completion\n");
        } else if audit.trace_differences.is_empty() {
            out.push_str("- Trace rerun matched the first recording\n");
        } else {
            for diff in &audit.trace_differences {
                out.push_str(&format!(
                    "- Trace rerun differed in {} ({} records, rerun_failed={})\n",
                    md_code(&diff.binary),
                    diff.records,
                    diff.rerun_failed
                ));
            }
        }
        out.push('\n');
    }

    let mut notes = Vec::new();
    notes.extend(left_out_note(report, md_code));
    if report.mutants_not_compiled > 0 {
        notes.push(format!(
            "{} mutants not evaluated (not part of this build; try other `--features`)",
            report.mutants_not_compiled
        ));
    }
    let not_evaluated = report
        .mutants_not_evaluated
        .saturating_sub(report.mutants_not_compiled)
        .saturating_sub(report.unevaluated_changes().count());
    if not_evaluated > 0 {
        notes.push(if report.interrupted {
            format!("{not_evaluated} mutants not evaluated (interrupted before completion)")
        } else {
            format!("{not_evaluated} mutants not evaluated")
        });
    }
    if report.external_sigkills > 0 {
        notes.push(format!(
            "Mutant or witness runs left unevaluated by external SIGKILL: {}",
            report.external_sigkills
        ));
    }
    if report.failed_builds > 0 {
        notes.push(format!(
            "{} (the run cannot pass)",
            failed_builds_phrase(report.failed_builds)
        ));
    }
    if report.mutants_not_built > 0 {
        notes.push(format!(
            "{} mutants require `--rebuild`",
            report.mutants_not_built
        ));
    }
    if !report.skipped.is_empty() {
        notes.push(format!("{} skipped entries", report.skipped.len()));
    }
    if let Some(note) = unreported_survivors_note(&report.survivor_breakdown) {
        notes.push(md_text(&note));
    }
    if !report.unassessed_test_changes.is_empty() {
        notes.push(format!(
            "integration test changes in {} are not evaluated under `--since`",
            report
                .unassessed_test_changes
                .iter()
                .map(|f| md_code(f))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !notes.is_empty() {
        out.push_str("## Notes\n\n");
        for note in notes {
            out.push_str(&format!("- {note}\n"));
        }
        out.push('\n');
    }

    sanitize_terminal(&out)
}

/// Renders a workspace run as a single Markdown document covering all completed packages
/// and any package-level errors or early interruption.
pub fn render_workspace_markdown(
    reports: &[Report],
    errors: &[(String, String)],
    show_unreached: bool,
    interrupted: bool,
) -> String {
    render_workspace_markdown_impl(reports, errors, show_unreached, interrupted, false)
}

/// Renders a workspace run as a compact Markdown PR summary with folded `<details>` blocks.
pub fn render_workspace_markdown_summary(
    reports: &[Report],
    errors: &[(String, String)],
    show_unreached: bool,
    interrupted: bool,
) -> String {
    render_workspace_markdown_impl(reports, errors, show_unreached, interrupted, true)
}

/// The section of a workspace's Markdown report on the members there was nothing to run
/// for, to follow what [`render_workspace_markdown`] gives.
#[doc(hidden)]
pub fn render_workspace_left_out_markdown(left_out: &[(String, String)], first: bool) -> String {
    let mut out = String::new();
    if left_out.is_empty() {
        return out;
    }
    if !first {
        out.push_str("\n---\n\n");
    }
    out.push_str("## Skipped Packages\n\n");
    for (package, reason) in left_out {
        out.push_str(&format!("- {}: {}\n", md_code(package), md_text(reason)));
    }
    sanitize_terminal(&out)
}

fn render_workspace_markdown_impl(
    reports: &[Report],
    errors: &[(String, String)],
    show_unreached: bool,
    interrupted: bool,
    compact: bool,
) -> String {
    let mut out = String::new();
    if interrupted {
        if reports.is_empty() && errors.is_empty() {
            out.push_str("# Targeted Mutation Workspace Report\n\n");
            out.push_str(
                "> **Interrupted**: stopped early before any workspace member completed.\n",
            );
            return sanitize_terminal(&out);
        }
        out.push_str(
            "> **Interrupted**: workspace run stopped early before all members completed.\n\n",
        );
    }
    for (idx, report) in reports.iter().enumerate() {
        if idx > 0 {
            out.push_str("---\n\n");
        }
        out.push_str(&render_markdown_impl(report, show_unreached, compact));
    }
    if !errors.is_empty() {
        if !reports.is_empty() {
            out.push_str("---\n\n");
        }
        out.push_str("## Package Errors\n\n");
        for (pkg, err) in errors {
            out.push_str(&format!("- {}: {}\n", md_code(pkg), md_text(err)));
        }
    }
    sanitize_terminal(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::discover;

    /// The code spans of `text` as CommonMark reads them: a run of backticks opens a
    /// span that the next run of the same length closes; a run that nothing closes is
    /// text. Returns the contents of the spans and the text outside them.
    fn read_code_spans(text: &str) -> (Vec<String>, String) {
        let chars: Vec<char> = text.chars().collect();
        let (mut spans, mut outside) = (vec![], String::new());
        let mut i = 0;
        while i < chars.len() {
            if chars[i] != '`' {
                outside.push(chars[i]);
                i += 1;
                continue;
            }
            let run = chars[i..].iter().take_while(|c| **c == '`').count();
            let mut j = i + run;
            let mut close = None;
            while j < chars.len() {
                if chars[j] == '`' {
                    let len = chars[j..].iter().take_while(|c| **c == '`').count();
                    if len == run {
                        close = Some(j);
                        break;
                    }
                    j += len;
                } else {
                    j += 1;
                }
            }
            match close {
                Some(end) => {
                    let mut content: String = chars[i + run..end].iter().collect();
                    if content.len() >= 2
                        && content.starts_with(' ')
                        && content.ends_with(' ')
                        && !content.chars().all(|c| c == ' ')
                    {
                        content = content[1..content.len() - 1].to_string();
                    }
                    spans.push(content);
                    i = end + run;
                }
                None => {
                    outside.extend(&chars[i..i + run]);
                    i += run;
                }
            }
        }
        (spans, outside)
    }

    #[test]
    fn a_code_span_holds_its_text_whatever_backticks_it_has() {
        for code in [
            "a < b",
            "s.contains(\"`\")",
            "`",
            "``",
            "`a",
            "a`",
            "a``b```c",
            " `a` ",
            " a ",
            "  ",
            "",
        ] {
            let span = code_span(code);
            let (spans, outside) = read_code_spans(&span);
            assert_eq!(outside, "", "{code:?} as {span:?}");
            assert_eq!(spans.len(), 1, "{code:?} as {span:?}");
            // An empty text is shown as one space: two backticks alone are no span.
            let expected = if code.is_empty() { " " } else { code };
            assert_eq!(spans[0], expected, "{code:?} as {span:?}");
        }
        // Text without backticks is wrapped as before.
        assert_eq!(code_span("age >= 19"), "`age >= 19`");
    }

    proptest::proptest! {
        #[test]
        fn any_text_without_line_breaks_is_one_code_span(code in "[ `a<>\\[\\]_*\\\\|]{0,12}") {
            let span = code_span(&code);
            let (spans, outside) = read_code_spans(&span);
            proptest::prop_assert_eq!(outside, "");
            proptest::prop_assert_eq!(spans.len(), 1);
            if !code.is_empty() {
                proptest::prop_assert_eq!(&spans[0], &code);
            }
        }
    }

    #[test]
    fn external_sigkill_is_reported_as_incomplete() {
        let mut report = Report {
            sites: 2,
            mutants_run: 1,
            mutants_killed: 1,
            mutants_not_evaluated: 1,
            external_sigkills: 1,
            ..Report::default()
        };
        assert!(report.has_unsettled_results());
        report.record_evaluation();
        assert_eq!(report.evaluation, Some(Evaluation::Partial));
        for rendered in [
            render_text(&report, false),
            render_markdown(&report, false),
            render_markdown_summary(&report, false),
        ] {
            assert!(rendered.contains("external SIGKILL"), "{rendered}");
        }
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&report)).unwrap();
        assert_eq!(sarif["runs"][0]["properties"]["external_sigkills"], 1);
    }

    /// A build that ended without a verdict where no mutant is counted as not evaluated
    /// for it (an audit twin, an existing witness): the evaluation is still partial, so
    /// the baseline is not pruned as after a complete run, and every format names it.
    #[test]
    fn a_failed_build_alone_makes_the_evaluation_partial_and_is_shown() {
        let mut report = Report {
            package: "demo".into(),
            sites: 1,
            mutants_run: 1,
            mutants_killed: 1,
            failed_builds: 1,
            ..Report::default()
        };
        assert!(report.is_incomplete_evaluation());
        report.record_evaluation();
        assert_eq!(report.evaluation, Some(Evaluation::Partial));
        for (format, rendered) in [
            ("text", render_text(&report, false)),
            ("markdown", render_markdown(&report, false)),
            ("markdown-summary", render_markdown_summary(&report, false)),
        ] {
            assert!(
                rendered.contains("1 build ended without a verdict"),
                "{format}: {rendered}"
            );
        }
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&report)).unwrap();
        assert_eq!(
            sarif["runs"][0]["properties"]["failed_builds"], 1,
            "{sarif:#}"
        );
        assert_eq!(
            sarif["runs"][0]["properties"]["evaluation"], "partial",
            "{sarif:#}"
        );
        // None: nothing is added.
        let clean = Report {
            failed_builds: 0,
            ..report.clone()
        };
        assert!(!render_text(&clean, false).contains("without a verdict"));
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&clean)).unwrap();
        assert!(
            sarif["runs"][0]["properties"]
                .get("failed_builds")
                .is_none()
        );
    }

    /// The runs of backticks in `text`, in order, by length.
    fn backtick_runs(text: &str) -> Vec<usize> {
        text.split(|c| c != '`')
            .map(str::len)
            .filter(|len| *len > 0)
            .collect()
    }

    proptest::proptest! {
        /// Sanitizing removes control characters, escape sequences and bidi controls,
        /// and never a backtick, and never joins the backticks on either side of what it
        /// removed: the fence `code_span` chose before is still the fence after.
        #[test]
        fn sanitizing_keeps_every_run_of_backticks(
            text in "[`a\\[\\]\\\\P_\u{7}\u{1b}\u{9b}\u{9d}\u{90}\u{9c}\u{202e}\n\r\t]{0,16}"
        ) {
            let runs = backtick_runs(&text);
            proptest::prop_assert_eq!(&backtick_runs(&sanitize_inline(&text)), &runs);
            proptest::prop_assert_eq!(&backtick_runs(&sanitize_terminal(&text)), &runs);
        }
    }

    /// A control character between two backticks of a string literal is removed when
    /// the report is rendered, after `code_span` chose the fence for the text with it.
    /// The backticks on either side stay apart, so the fence still closes the span
    /// where the text ends, in text and in Markdown.
    #[test]
    fn a_control_character_between_backticks_does_not_close_the_code_span() {
        let src = "fn f(s: &str) -> bool {\n    s.starts_with(\"`\u{7}`\")\n}\n";
        let sites = discover(src, 0).unwrap().sites;
        let site = sites
            .iter()
            .find(|site| matches!(site.kind, SiteKind::StrAffix { .. }))
            .expect("a string pattern site");
        let finding = str_affix_gap_finding("src/lib.rs", site, true).expect("a finding");
        let report = Report {
            package: "demo".into(),
            findings: vec![finding],
            ..Report::default()
        };
        for (format, rendered) in [
            ("text", render_text(&report, false)),
            ("markdown", render_markdown(&report, false)),
            ("markdown-summary", render_markdown_summary(&report, false)),
        ] {
            assert!(!rendered.contains('\u{7}'), "{format}: {rendered}");
            let mut seen = false;
            // The lines that set the source in code spans (the text report also quotes
            // the source line as it is, without one).
            for line in rendered
                .lines()
                .filter(|line| line.contains("(\"`") && line.contains("``"))
            {
                seen = true;
                let (spans, outside) = read_code_spans(line);
                assert!(
                    !outside.contains('(') && !outside.contains("\")"),
                    "{format}: source text outside its code span in {line:?} (outside: {outside:?})"
                );
                assert!(
                    spans.iter().any(|span| span.contains("(\"`\u{fffd}`\")")),
                    "{format}: {line:?} as {spans:?}"
                );
            }
            assert!(seen, "{format}: {rendered}");
        }
    }

    /// Every mutant description and every line of a finding keeps source text inside
    /// its code spans, whatever backticks the source has: nothing outside a span is a
    /// backtick.
    #[test]
    fn source_text_with_backticks_stays_inside_its_code_spans() {
        let src = r#"
fn f(s: &str, t: &str, n: u32, m: u32, v: &[u32], x: f64, o: Option<u32>) -> bool {
    let _ = s.contains("`");
    let _ = s.contains("``a``");
    let _ = s.starts_with("`");
    let _ = s.replace("`", "``");
    let _ = s.replacen("`", "x", 2);
    let _ = s.trim_start_matches('`');
    let _ = s.eq_ignore_ascii_case("`");
    let _ = s == "`";
    let _ = n.min("`".len() as u32);
    let _ = n.clamp("`".len() as u32, m);
    let _ = x.floor() > "`".len() as f64;
    let _ = n.saturating_sub("`".len() as u32);
    let _ = v.first() == Some(&("`".len() as u32));
    let _ = v.iter().take("`".len());
    let _ = v.iter().all(|e| *e > "`".len() as u32);
    let _ = v.iter().position(|e| *e == "`".len() as u32);
    let _ = (n as i32 - "`".len() as i32).abs();
    let _ = n.to_be_bytes() == "`".len().to_be_bytes();
    let _ = n.count_ones() > "`".len() as u32;
    let _ = (0.."`".len()).contains(&(n as usize));
    let _ = ["`", "``"].contains(&s);
    let _ = -("`".len() as i32);
    let _ = !s.is_empty() && t == "`";
    let _ = s == "`" || t != "``";
    let _ = n + "`".len() as u32;
    let _ = n & "`".len() as u32;
    let mut k = 0;
    k += "`".len();
    println!("`{}`", k);
    match s {
        "`" => return true,
        _ => {}
    }
    for _ in 0..n {
        if s == "`" {
            break;
        }
    }
    if "`".len() > n as usize {
        return s.len() >= "``".len();
    }
    o.is_some() && "`" < s
}

fn g(s: &str) -> Option<&str> {
    if s == "`" { None } else { Some("`") }
}
"#;
        let sites = discover(src, 0).unwrap().sites;
        assert!(sites.len() > 30, "{}", sites.len());
        let mut mutations = vec![
            Mutation::Const(true),
            Mutation::Const(false),
            Mutation::Negate,
            Mutation::ShiftF(0.5),
            Mutation::ShiftF(-0.5),
            Mutation::Delete,
            Mutation::LogicSwap,
            Mutation::LogicDropRhs,
            Mutation::LogicDropLhs,
            Mutation::ArithSwap,
            Mutation::ArithSwap2,
            Mutation::DropNot,
            Mutation::RangeEnd,
            Mutation::MinMax,
            Mutation::OtherEnd,
            Mutation::StrContains,
            Mutation::StrReplaceMultiplicity,
            Mutation::ClampDropLower,
            Mutation::ClampDropUpper,
            Mutation::RoundAlt1,
            Mutation::RoundAlt2,
            Mutation::QuantifierSwap,
            Mutation::SaturatingSwap,
            Mutation::TrimAlt1,
            Mutation::TrimAlt2,
            Mutation::StrExactEq,
            Mutation::DropAbs,
            Mutation::IterLimitDrop,
            Mutation::EndianSwap,
            Mutation::BitCountSwap,
            Mutation::LoopCtrlSwap,
            Mutation::DropLiteralElem(0),
            Mutation::DropLiteralElem(1),
            Mutation::PositionSwap,
        ];
        mutations.extend(CmpOp::ALL.map(Mutation::Op));
        mutations.extend([-2, -1, 1, 2].map(Mutation::Shift));
        let check = |what: &str, text: &str| {
            let (_, outside) = read_code_spans(text);
            assert!(
                !outside.contains('`'),
                "{what}: a backtick outside the code spans of {text:?} (outside: {outside:?})"
            );
        };
        let check_finding = |what: &str, finding: &Finding| {
            for line in finding_body(finding, false) {
                check(what, &line);
            }
            let (survivors, more): (&[String], Vec<&String>) = match finding {
                Finding::InputGap {
                    survivors,
                    add_tests,
                    observed,
                    ..
                } => (survivors, add_tests.iter().chain(observed).collect()),
                Finding::AssertionGap { survivors, .. } => (survivors, vec![]),
                Finding::Survivor {
                    survivors, advice, ..
                } => (survivors, advice.iter().collect()),
            };
            for line in survivors.iter().chain(more) {
                check(what, line);
            }
        };
        let mut findings = 0;
        for site in &sites {
            let what = format!("{:?} at {}:{}", site.kind, site.line, site.column);
            for &m in &mutations {
                check(&format!("{what} {m:?}"), &describe(site, m));
            }
            let file = "src/lib.rs";
            let mut produced: Vec<Option<Finding>> = vec![
                slice_end_gap_finding(file, site, true),
                min_max_gap_finding(file, site, true),
                str_affix_gap_finding(file, site, true),
                str_replace_gap_finding(file, site, true),
                saturating_gap_finding(file, site, true),
                str_case_eq_gap_finding(file, site, true),
                abs_gap_finding(file, site, true),
                iter_limit_gap_finding(file, site, true),
                endian_gap_finding(file, site, true),
                bit_count_gap_finding(file, site, true),
                range_contains_gap_finding(file, site, true),
                return_gap_finding(file, site, true, true),
                return_gap_finding(file, site, false, true),
                literal_set_gap_finding(file, site, 0, true),
                Some(guard_gap_finding(file, site, true, true)),
            ];
            for gap in [
                LogicGap::Unreached,
                LogicGap::RhsNeverDecides,
                LogicGap::LhsNeverDecides,
            ] {
                produced.push(logic_gap_finding(file, site, gap, true));
            }
            for &m in &mutations {
                produced.push(clamp_gap_finding(file, site, m, true));
                produced.push(rounding_gap_finding(file, site, m, true));
                produced.push(str_trim_gap_finding(file, site, m, true));
                produced.push(arith_gap_finding(file, site, m, true));
            }
            let mut obs = Obs::of_d(-3);
            obs.merge(&Obs::of_d(4));
            for gap in [
                InputGap::OneSided { always: true },
                InputGap::Boundary {
                    min_shift: -2,
                    max_shift: 2,
                    missing: vec![0, 1],
                    same: (0, 0),
                },
                InputGap::EqualNeverObserved {
                    flipped: CmpOp::Ge,
                    float_gap: None,
                    never_equal: false,
                    flip_left_out: false,
                },
            ] {
                produced.push(input_gap_finding(file, site, &gap, &obs, true));
            }
            for finding in produced.into_iter().flatten() {
                findings += 1;
                check_finding(&what, &finding);
            }
        }
        assert!(findings > 30, "{findings}");

        // A witness: the call, the test and the assertion are source text.
        let witness = VerifiedWitness {
            call: "f(\"`\")".into(),
            original: "1".into(),
            mutant: "2".into(),
            assertion: "assert_eq!(f(\"``\"), 1)".into(),
            field: None,
            guidance: None,
            individually_killed: None,
            in_test: None,
            in_test_line: None,
            in_test_column: None,
        };
        for line in witness_lines(&witness, false) {
            check("witness", &line);
        }
        let in_test = VerifiedWitness {
            in_test: Some("tests::`odd`".into()),
            in_test_line: Some(3),
            in_test_column: Some(9),
            ..witness
        };
        for line in witness_lines(&in_test, false) {
            check("witness in a test", &line);
        }
    }

    #[test]
    fn evaluation_distinguishes_no_sites_no_mutants_partial_and_completed_work() {
        let mut report = Report::default();
        report.record_evaluation();
        assert_eq!(report.evaluation, Some(Evaluation::NoSites));
        report.sites = 1;
        report.record_evaluation();
        assert_eq!(report.evaluation, Some(Evaluation::NoMutantsExecuted));
        assert!(render_text(&report, false).contains("No mutants executed."));
        assert!(render_text(&report, false).contains("--source-only"));
        // When every candidate was skipped as unviable/uncompilable with no unreached,
        // unbuilt, or unevaluated sites, suggesting --source-only would not help.
        report.unviable_mutants = 1;
        let unbuildable_text = render_text(&report, false);
        assert!(unbuildable_text.contains("No mutants executed."));
        assert!(
            !unbuildable_text.contains("--source-only"),
            "{unbuildable_text}"
        );
        // Mixed with unevaluated or unbuilt candidates keeps the --source-only hint.
        report.mutants_not_evaluated = 1;
        assert!(render_text(&report, false).contains("--source-only"));
        report.mutants_not_evaluated = 0;
        report.mutants_not_built = 1;
        assert!(render_text(&report, false).contains("--source-only"));
        report.mutants_not_built = 0;
        report.unviable_mutants = 0;
        report.mutants_run = 1;
        report.mutants_killed = 1;
        report.record_evaluation();
        assert_eq!(report.evaluation, None);
        assert!(report.counts_reconcile());
        assert!(!render_text(&report, false).contains("No mutants executed."));
        assert!(!render_text(&report, false).contains("partial evaluation"));

        report.mutants_not_built = 3;
        report.record_evaluation();
        assert_eq!(report.evaluation, Some(Evaluation::Partial));
        assert!(render_text(&report, false).contains("partial evaluation"));
    }

    #[test]
    fn empty_narrowed_scope_is_partial_and_preserves_baseline_entries() {
        let mut report = Report {
            weakened_checks: Some(WeakenedChecks {
                narrowed_to_changed_fns: true,
                narrowed_out_sites: 1,
                narrowed_out_mutants: 3,
                ..WeakenedChecks::default()
            }),
            ..Report::default()
        };
        assert!(report.is_incomplete_evaluation());
        report.record_evaluation();
        assert_eq!(report.evaluation, Some(Evaluation::Partial));
        assert!(report.counts_reconcile());
        for output in [
            render_text(&report, false),
            render_markdown(&report, false),
            render_markdown_summary(&report, false),
        ] {
            let output = output.to_lowercase();
            assert!(!output.contains("no mutation sites"), "{output}");
            assert!(output.contains("partial evaluation"), "{output}");
            assert!(output.contains("1 site and 3 mutants excluded"), "{output}");
        }

        for (sites, mutants) in [(1, 0), (0, 1), (1, 3)] {
            report.weakened_checks = Some(WeakenedChecks {
                narrowed_out_sites: sites,
                narrowed_out_mutants: mutants,
                ..WeakenedChecks::default()
            });
            assert!(!report.counts_reconcile());
        }
    }

    #[test]
    fn a_run_whose_results_contradict_each_other_is_partial() {
        let mut report = Report {
            sites: 1,
            mutants_run: 3,
            mutants_killed: 3,
            ..Report::default()
        };
        assert_eq!(report.compute_evaluation(), None);
        report.unstable.push(Location {
            file: "src/lib.rs".into(),
            line: 1,
            column: 1,
            code: "x".into(),
            ..Location::default()
        });
        assert_eq!(report.compute_evaluation(), Some(Evaluation::Partial));
    }

    /// A run whose every gap is accepted is whole without a mutant run, and nothing else is.
    #[test]
    fn a_run_with_only_accepted_gaps_is_complete() {
        let accepted = || Report {
            sites: 2,
            suppressed: 1,
            ..Report::default()
        };
        assert_eq!(accepted().compute_evaluation(), None);
        let place = || Location {
            file: "src/lib.rs".into(),
            line: 1,
            column: 1,
            code: "x".into(),
            ..Location::default()
        };
        type Change = fn(&mut Report);
        let changes: [(&str, Change); 6] = [
            ("nothing accepted", |report| report.suppressed = 0),
            ("a mutant not built", |report| report.mutants_not_built = 1),
            ("a mutant not judged", |report| {
                report.mutants_not_evaluated = 1
            }),
            ("a failed build", |report| report.failed_builds = 1),
            ("interrupted", |report| report.interrupted = true),
            ("unfinished comparison", |report| {
                report.weakened_checks = Some(WeakenedChecks {
                    sites: 1,
                    not_evaluated: 1,
                    skipped_reason: Some(WeakenedSkipReason::Capped),
                    ..WeakenedChecks::default()
                });
            }),
        ];
        for (what, change) in changes {
            let mut report = accepted();
            change(&mut report);
            assert!(report.compute_evaluation().is_some(), "{what}");
        }
        let mut unreached = accepted();
        unreached.unreached.push(place());
        assert_eq!(
            unreached.compute_evaluation(),
            Some(Evaluation::NoMutantsExecuted)
        );
        let site = site_of("fn f(a: bool, b: bool) -> bool { a && b }");
        let mut open = accepted();
        (open.findings).extend(logic_swap_gap_finding("src/lib.rs", &site, true));
        assert_eq!(
            open.compute_evaluation(),
            Some(Evaluation::NoMutantsExecuted)
        );
    }

    #[test]
    fn evaluation_pict_table() {
        let table = include_str!("../tests/data/report_evaluation.pict.tsv");
        let mut lines = table.lines();
        let header = lines.next().expect("header");
        assert_eq!(
            header,
            "sites\tmutants_run\tskipped_entries\tskipped_sites\tunparseable_source\tmutants_not_built\tmutants_not_evaluated\tunconfirmed_timeouts\tsource_only_timeout\thas_gaps\tsource_only\tchange_not_evaluated\tfailed_builds\tweakened_scope\tnot_compiled"
        );
        let dummy = || Location {
            file: "src/lib.rs".into(),
            line: 1,
            column: 1,
            code: "x".into(),
            ..Location::default()
        };
        let mut rows = 0;
        for line in lines.filter(|line| !line.trim().is_empty()) {
            rows += 1;
            let cols: Vec<&str> = line.split('\t').collect();
            assert_eq!(cols.len(), 15, "row: {line}");
            let weakened_checks = match cols[13] {
                "none" => None,
                "narrowed_out" => Some(WeakenedChecks {
                    narrowed_to_changed_fns: true,
                    narrowed_out_sites: 1,
                    narrowed_out_mutants: 3,
                    ..WeakenedChecks::default()
                }),
                "capped" => Some(WeakenedChecks {
                    sites: 1,
                    not_evaluated: 1,
                    skipped_reason: Some(WeakenedSkipReason::Capped),
                    ..WeakenedChecks::default()
                }),
                "baseline_failed" => Some(WeakenedChecks {
                    skipped_reason: Some(WeakenedSkipReason::PreviousTestsFailed),
                    ..WeakenedChecks::default()
                }),
                other => panic!("unexpected weakened_scope: {other}"),
            };
            let change_not_evaluated = cols[11] == "true";
            let failed_builds = usize::from(cols[12] == "nonzero");
            let mut skipped = if cols[4] == "true" {
                vec![SkippedSite::new(
                    dummy(),
                    (1, 2),
                    SkipReason::UnparseableSource,
                    Some("parse error".into()),
                )]
            } else if cols[2] == "nonempty" && !change_not_evaluated {
                vec![SkippedSite::new(
                    dummy(),
                    (1, 2),
                    SkipReason::ProbeReplacedBySourceRebuild,
                    None,
                )]
            } else {
                vec![]
            };
            if change_not_evaluated {
                skipped.push(SkippedSite::new(
                    Location {
                        file: "src/stray`[x](y).rs".into(),
                        line: 1,
                        column: 1,
                        ..Location::default()
                    },
                    (1, 1),
                    SkipReason::ChangeNotEvaluated,
                    Some("no module declaration leads to it".into()),
                ));
            }
            let source_only_timeout = cols[8] == "true";
            let mut report = Report {
                sites: usize::from(cols[0] == "nonzero"),
                mutants_run: usize::from(cols[1] == "nonzero"),
                mutants_killed: usize::from(cols[1] == "nonzero"),
                mutants_timed_out: usize::from(source_only_timeout),
                skipped,
                skipped_sites: usize::from(cols[3] == "nonzero"),
                mutants_not_built: usize::from(cols[5] == "nonzero"),
                // The driver counts a change it did not evaluate among the mutants not
                // evaluated; `cols[6]` is about mutants.
                mutants_not_evaluated: usize::from(cols[6] == "nonzero")
                    + usize::from(cols[14] == "some")
                    + usize::from(change_not_evaluated),
                mutants_not_compiled: usize::from(cols[14] != "none"),
                failed_builds,
                weakened_checks,
                timeout_rechecks: TimeoutRechecks {
                    first_pass: usize::from(cols[7] == "nonzero"),
                    unconfirmed: usize::from(cols[7] == "nonzero"),
                    ..TimeoutRechecks::default()
                },
                analysis: Analysis {
                    source_only: cols[10] == "true",
                    ..Analysis::default()
                },
                ..Report::default()
            };
            report.record_evaluation();
            let expected = match cols[1] {
                "zero" => {
                    if cols[0] == "zero"
                        && cols[2] == "empty"
                        && cols[5] == "zero"
                        && cols[6] == "zero"
                        && cols[12] == "zero"
                        && cols[13] != "baseline_failed"
                    {
                        Some(if cols[13] == "none" {
                            Evaluation::NoSites
                        } else {
                            Evaluation::Partial
                        })
                    } else {
                        Some(Evaluation::NoMutantsExecuted)
                    }
                }
                "nonzero" => {
                    if cols[3] == "nonzero"
                        || cols[4] == "true"
                        || cols[5] == "nonzero"
                        || cols[6] == "nonzero"
                        || cols[7] == "nonzero"
                        || source_only_timeout
                        || change_not_evaluated
                        || failed_builds > 0
                        || cols[13] != "none"
                    {
                        Some(Evaluation::Partial)
                    } else {
                        None
                    }
                }
                other => panic!("unexpected mutants_run value: {other}"),
            };
            assert_eq!(report.evaluation, expected, "row: {line}");
            assert_eq!(
                report.is_incomplete_evaluation(),
                matches!(
                    expected,
                    Some(Evaluation::Partial | Evaluation::NoMutantsExecuted)
                ),
                "row: {line}"
            );
            // A change that was not evaluated is named, in every format meant for people.
            for (format, rendered) in [
                ("text", render_text(&report, false)),
                ("markdown", render_markdown(&report, false)),
                ("markdown-summary", render_markdown_summary(&report, false)),
            ] {
                let named = match format {
                    "text" => rendered.contains("src/stray`[x](y).rs"),
                    _ => rendered.contains("``src/stray`[x](y).rs``"),
                };
                assert_eq!(
                    named, change_not_evaluated,
                    "row: {line}: {format}\n{rendered}"
                );
                assert_eq!(
                    rendered.contains("not evaluated: no module declaration leads to it"),
                    change_not_evaluated,
                    "row: {line}: {format}\n{rendered}"
                );
                // Where the change is the one thing counted as not evaluated, no mutant
                // is said to be.
                if change_not_evaluated && cols[6] == "zero" {
                    assert!(
                        !rendered.contains("mutants not evaluated"),
                        "row: {line}: {format}\n{rendered}"
                    );
                }
            }
            assert!(report.counts_reconcile(), "row: {line}");
            let text = render_text(&report, false);
            assert_eq!(
                text.contains("partial evaluation"),
                expected == Some(Evaluation::Partial),
                "row: {line}\n{text}"
            );
        }
        assert!(rows >= 11, "expected PICT table rows, got {rows}");
    }

    #[test]
    fn survivor_breakdown_reconciles_and_renders_unreported_reasons() {
        let mut report = Report {
            package: "demo".into(),
            sites: 5,
            mutants_run: 11,
            mutants_killed: 4,
            mutants_timed_out: 1,
            mutants_survived: 7,
            survivor_breakdown: SurvivorBreakdown {
                reported: 1,
                suppressed: 1,
                redundant_constant: 2,
                preexisting_unchanged: 1,
                unchanged_not_compared: 1,
                unconfirmed_gap: 1,
            },
            ..Report::default()
        };
        assert!(report.counts_reconcile());
        report.record_evaluation();
        assert_eq!(report.evaluation, Some(Evaluation::Partial));
        let text = render_text(&report, false);
        assert!(
            text.contains(
                "(5 surviving mutants not reported as findings: 2 redundant constant, 1 preexisting in unchanged code, 1 in unchanged code (earlier tests could not be evaluated), 1 from unconfirmed gaps)"
            ),
            "{text}"
        );

        report.survivor_breakdown.reported = 0;
        assert!(!report.counts_reconcile());
        report.survivor_breakdown.reported = 1;
        report.mutants_timed_out = 5;
        assert!(!report.counts_reconcile());

        // Overflow in breakdown addition must not panic or wrap to a false match.
        let overflow = Report {
            mutants_run: 0,
            mutants_killed: 0,
            mutants_survived: 0,
            survivor_breakdown: SurvivorBreakdown {
                reported: usize::MAX,
                suppressed: 1,
                ..SurvivorBreakdown::default()
            },
            ..Report::default()
        };
        assert!(!overflow.counts_reconcile());
    }

    fn results_of(sarif: &serde_json::Value) -> &Vec<serde_json::Value> {
        sarif["runs"][0]["results"].as_array().unwrap()
    }

    fn or_site() -> Site {
        site_of("fn f(a: bool, b: bool) -> bool { a || b }")
    }

    fn assign_kind() -> SiteKind {
        SiteKind::Arith {
            op: ArithOp::Add,
            assign: true,
            lhs: "*total".into(),
            rhs: "fee".into(),
            gap: (0, 0),
            local_types: vec![],
            shadowed_prims: vec![],
            cast_probes: vec![],
        }
    }

    fn site_of(src: &str) -> Site {
        discover(src, 0)
            .unwrap()
            .sites
            .into_iter()
            .find(|s| !matches!(s.kind, SiteKind::Return { .. } | SiteKind::Body { .. }))
            .unwrap()
    }

    #[test]
    fn describes_mutants_at_source_level() {
        let rhs = site_of("fn f(age: u32) -> bool { age >= 18 }");
        assert_eq!(describe(&rhs, Mutation::Shift(1)), "`age >= 19`");
        assert_eq!(describe(&rhs, Mutation::Shift(-2)), "`age >= 16`");
        assert_eq!(describe(&rhs, Mutation::Negate), "`!(age >= 18)`");
        assert_eq!(describe(&rhs, Mutation::Const(false)), "`false`");
        assert_eq!(describe(&rhs, Mutation::Op(CmpOp::Gt)), "`age > 18`");

        // 18 <= age shifted by +1 is 18 <= age + 1, i.e. 17 <= age.
        let lhs = site_of("fn f(age: i32) -> bool { 18 <= age }");
        assert_eq!(describe(&lhs, Mutation::Shift(1)), "`17 <= age`");

        let none = site_of("fn f(a: u32, b: u32) -> bool { a >= b }");
        assert_eq!(describe(&none, Mutation::Shift(1)), "`a > b`");
        assert_eq!(
            describe(&none, Mutation::Shift(2)),
            "`a >= b + 2` (without overflow)"
        );
        assert_eq!(
            describe(&none, Mutation::Shift(-1)),
            "`a >= b - 1` (without overflow)"
        );
        let lt = site_of("fn f(a: u32, b: u32) -> bool { a < b }");
        assert_eq!(describe(&lt, Mutation::Shift(1)), "`a <= b`");

        let stmt = site_of("fn f(s: &mut S) { s.check(\n  1,\n  2); }");
        assert_eq!(
            describe(&stmt, Mutation::Delete),
            "delete `s.check( 1, 2);`"
        );
    }

    /// The source-level form must mean the same as the planner's `Shift`.
    #[test]
    fn literal_shift_rendering_matches_shift_semantics() {
        use crate::plan::eval_mutated_d;
        for op in [CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge] {
            for shift in [-2, -1, 1, 2] {
                for other in -5..=5i128 {
                    let k = 1i128;
                    // literal on the right: `x op k+shift`
                    assert_eq!(
                        op.eval_d(other - (k + shift)),
                        eval_mutated_d(op, Mutation::Shift(shift), other - k)
                    );
                    // literal on the left: `k-shift op x`
                    assert_eq!(
                        op.eval_d((k - shift) - other),
                        eval_mutated_d(op, Mutation::Shift(shift), k - other)
                    );
                }
            }
        }
        // And the operator flips used when neither side is a literal.
        for (op, shift, flipped) in [
            (CmpOp::Ge, 1, CmpOp::Gt),
            (CmpOp::Gt, -1, CmpOp::Ge),
            (CmpOp::Le, -1, CmpOp::Lt),
            (CmpOp::Lt, 1, CmpOp::Le),
        ] {
            for d in -3..=3 {
                assert_eq!(
                    flipped.eval_d(d),
                    eval_mutated_d(op, Mutation::Shift(shift), d)
                );
            }
        }
    }

    /// For every value of a small type: a mutant is shown as a constant exactly where it is
    /// one, and any other names a number the type has.
    #[test]
    fn a_threshold_the_type_rules_out_is_shown_as_the_constant_it_is() {
        let written = site_of("fn f(x: u8) -> bool { x < 3 }");
        let mut constants = 0;
        for (low, high) in [(0i128, 7i128), (-4, 3)] {
            for number in low..=high {
                for literal in [LiteralSide::Rhs(number), LiteralSide::Lhs(number)] {
                    for op in CmpOp::ALL {
                        let mut site = written.clone();
                        let SiteKind::Cmp {
                            op: site_op,
                            literal: site_literal,
                            ..
                        } = &mut site.kind
                        else {
                            unreachable!()
                        };
                        (*site_op, *site_literal) = (op, literal);
                        let shifts = (-9..=9).map(|d| (op, d, Mutation::Shift(d)));
                        let ops = CmpOp::ALL.map(|other| (other, 0, Mutation::Op(other)));
                        for (op, shift, mutation) in shifts.chain(ops) {
                            // `lhs op rhs + shift`, as the mutant is defined.
                            let mut values = (low..=high).map(|x| match literal {
                                LiteralSide::Lhs(k) => op.eval_d(k - (x + shift)),
                                _ => op.eval_d(x - (number + shift)),
                            });
                            let first = values.next().unwrap();
                            let constant = values.all(|value| value == first);
                            let shown = describe_within(
                                &site,
                                mutation,
                                Some(Compared::Integer((low, high))),
                            );
                            if constant {
                                constants += 1;
                                assert_eq!(shown, format!("`{first}`"), "{literal:?} {mutation:?}");
                            } else {
                                assert_eq!(shown, describe(&site, mutation));
                                let moved = match literal {
                                    LiteralSide::Lhs(k) => k - shift,
                                    _ => number + shift,
                                };
                                assert!((low..=high).contains(&moved), "{literal:?} {mutation:?}");
                            }
                        }
                    }
                }
            }
        }
        assert!(constants > 500, "{constants}");
        // Nothing is said where the type is not known, or is not the one of the literal.
        for operand in [None, Some(Compared::Integer((-128, 2)))] {
            assert_eq!(
                describe_within(&written, Mutation::Shift(-4), operand),
                "`x < -1`"
            );
        }
    }

    #[test]
    fn thresholds_below_an_unsigned_type_are_one_survivor_that_compiles() {
        for (source, range, expected) in [
            // What the reports on `semver` and `smallvec` showed as `minor > -1`.
            (
                "fn f(x: u64) -> bool { x > 0 }",
                (0, u64::MAX as i128),
                vec!["`x > 1`", "`true`"],
            ),
            (
                "fn f(x: i64) -> bool { x > 0 }",
                (i64::MIN as i128, i64::MAX as i128),
                vec!["`x > 1`", "`x > -1`", "`x > -2`"],
            ),
            (
                "fn f(x: usize) -> bool { 0 < x }",
                (0, u64::MAX as i128),
                vec!["`true`", "`1 < x`"],
            ),
        ] {
            let site = site_of(source);
            let mut obs = Obs::of_d(-9);
            obs.merge(&Obs::of_d(9));
            let max_shift = if source.contains("0 < x") { 2 } else { 1 };
            let gap = InputGap::Boundary {
                min_shift: if max_shift == 2 { -1 } else { -2 },
                max_shift,
                missing: vec![0],
                same: (0, 0),
            };
            let finding = input_gap_finding_within(
                "f.rs",
                &site,
                &gap,
                &obs,
                true,
                Some(Compared::Integer(range)),
            )
            .unwrap();
            let mut shown = finding.survivors().to_vec();
            shown.sort();
            let mut expected: Vec<String> = expected.into_iter().map(String::from).collect();
            expected.sort();
            assert_eq!(shown, expected, "{source}");
            // How many mutants pass does not change with how they are written.
            assert_eq!(finding.survivor_count(), 3, "{source}");
        }
    }

    #[test]
    fn a_shared_id_is_what_comes_before_the_variant() {
        for shared in [
            "input_gap|src/lib.rs|f|x.clamp(a, b)|0",
            "survivor|src/lib.rs||a | b|12",
            "assertion_gap|src/lib.rs|f|x == '~'|3",
            "assertion_gap|src/lib.rs|f|\"|0~00000000\"|0",
        ] {
            assert_eq!(shared_finding_id(shared), shared);
            let first = finding_variant_id(shared, &["body|None|", ""]);
            assert_eq!(first.len(), shared.len() + 9, "{first}");
            assert_eq!(shared_finding_id(&first), shared);
            // The parts are kept apart, and the same parts give the same id.
            assert_ne!(first, finding_variant_id(shared, &["body|None", "|"]));
            assert_eq!(first, finding_variant_id(shared, &["body|None|", ""]));
        }
        // Baselines keep these: another hash would lose them.
        assert_eq!(
            finding_variant_id("k|f|i|c|0", &["body|None|", ""]),
            "k|f|i|c|0~58d6543e"
        );
        // An id of another making is left as it is.
        for id in ["", "a~b", "legacy id", "x|y~z", "x|~1"] {
            assert_eq!(shared_finding_id(id), id);
        }
    }

    #[test]
    fn missing_effects_are_explained_in_every_format() {
        let finding = |effects_missing| Finding::AssertionGap {
            at: Location {
                file: "src/lib.rs".into(),
                line: 3,
                column: 5,
                code: "x + 1".into(),
                ..Location::default()
            },
            survivors: vec!["`x - 1`".into()],
            tests: vec!["tests::t".into()],
            effects: vec![],
            effects_of: None,
            effects_missing,
            witness: None,
            likely_equivalent: None,
        };
        let report = |finding| Report {
            package: "p".into(),
            findings: vec![finding],
            ..Report::default()
        };
        for reason in EffectsMissing::ALL {
            let report = report(finding(Some(reason)));
            let value = serde_json::to_value(&report).unwrap();
            assert_eq!(value["findings"][0]["effects_missing"], reason.as_str());
            assert_eq!(value["findings"][0]["effects"], serde_json::json!([]));
            let words = reason.describe();
            let text = render_text(&report, false);
            assert!(
                text.contains(&format!("what the mutant changes is not known: {words}")),
                "{text}"
            );
            assert!(text.contains("add an assertion on what"), "{text}");
            assert!(render_markdown(&report, false).contains("is not known"));
            let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&report)).unwrap();
            let result = &sarif["runs"][0]["results"][0];
            assert_eq!(result["properties"]["effectsMissing"], reason.as_str());
            let found = crate::explain::parse_findings(&value.to_string()).unwrap();
            let explained = crate::explain::render_explanation_text(&found[0]);
            assert!(explained.contains(words), "{explained}");
        }
        // Reports without a reason are what they were.
        let report = report(finding(None));
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["findings"][0].get("effects_missing"), None);
        assert!(!render_text(&report, false).contains("is not known"));
    }

    /// The names services know a result by keep the wording that mutants had before.
    #[test]
    fn a_reworded_survivor_keeps_its_fingerprint() {
        let finding = |earlier: bool| {
            let (now, was) = ("`true`".to_string(), "`x > -1`".to_string());
            let mut at = Location {
                id: "assertion_gap|src/lib.rs|f|x > 0|0".into(),
                ..Location::default()
            };
            let survivors = if earlier {
                name_survivors(&mut at, vec![(now.clone(), was), (now.clone(), now)])
            } else {
                vec![was]
            };
            Finding::Survivor {
                at,
                survivors,
                advice: None,
                change_since: None,
                witness: None,
                likely_equivalent: None,
            }
        };
        let [now, was] = [true, false].map(finding);
        assert_eq!(now.survivors(), ["`true`"]);
        assert!(now.has_survivor("`x > -1`") && !now.has_survivor("`x > -2`"));
        assert_eq!(now.earlier_survivors(), ["`x > -1`", "`true`"]);
        assert_eq!(
            sarif_variant_fingerprints(&[was]),
            [Some(
                "assertion_gap|src/lib.rs|f|x > 0|0|[\"`x > -1`\"]".to_string()
            )]
        );
        assert_eq!(
            sarif_variant_fingerprints(&[now]),
            [Some(
                "assertion_gap|src/lib.rs|f|x > 0|0|[\"`true`\",\"`x > -1`\"]".to_string()
            )]
        );
    }

    #[test]
    fn sarif_names_the_version_and_where_the_code_ends() {
        let at = |end| Location {
            file: "src/lib.rs".into(),
            line: 3,
            column: 5,
            code: "x".into(),
            end,
            ..Location::default()
        };
        let regions = [
            (
                Some((4, 2)),
                serde_json::json!({"startLine": 3, "startColumn": 5, "endLine": 4, "endColumn": 2}),
            ),
            (
                Some((3, 6)),
                serde_json::json!({"startLine": 3, "startColumn": 5, "endLine": 3, "endColumn": 6}),
            ),
            // Not known, or no region.
            (None, serde_json::json!({"startLine": 3, "startColumn": 5})),
            (
                Some((3, 5)),
                serde_json::json!({"startLine": 3, "startColumn": 5}),
            ),
            (
                Some((2, 9)),
                serde_json::json!({"startLine": 3, "startColumn": 5}),
            ),
        ];
        let report = Report {
            unstable: regions.iter().map(|(end, _)| at(*end)).collect(),
            timings: Some(Timings {
                total_seconds: 1.5,
                ..Timings::default()
            }),
            ..Report::default()
        };
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&report)).unwrap();
        let run = &sarif["runs"][0];
        assert_eq!(run["tool"]["driver"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(run["properties"]["timings"]["total_seconds"], 1.5);
        for (result, (_, region)) in run["results"].as_array().unwrap().iter().zip(&regions) {
            assert_eq!(
                result["locations"][0]["physicalLocation"]["region"],
                *region
            );
        }
        // Neither is in the JSON report, whose locations are as they were.
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(
            value["unstable"][0],
            serde_json::json!({"file": "src/lib.rs", "line": 3, "column": 5, "code": "x"})
        );
        assert_eq!(
            serde_json::to_value(Report::default())
                .unwrap()
                .get("timings"),
            None
        );
    }

    #[test]
    fn boundary_finding_for_the_age_check() {
        let site = site_of("fn f(age: u32) -> bool { age >= 18 }");
        let mut obs = Obs::of_d(-1);
        obs.merge(&Obs::of_d(2));
        let gap = InputGap::Boundary {
            min_shift: 0,
            max_shift: 2,
            missing: vec![0],
            same: (0, 0),
        };
        let finding = input_gap_finding("src/lib.rs", &site, &gap, &obs, true).unwrap();
        assert_eq!(
            finding,
            Finding::InputGap {
                at: Location {
                    file: "src/lib.rs".into(),
                    line: 1,
                    column: 26,
                    code: "age >= 18".into(),
                    origin: finding.at().origin.clone(),
                    ..Location::default()
                },
                survivors: vec!["`age >= 19`".into(), "`age >= 20`".into()],
                survivor_count: 2,
                add_tests: vec![
                    "`age` = 18 if equality is reachable (the original gives true)".into()
                ],
                observed: Some("nearest values the tests passed: `age` = 17, 20".into()),
                tests: vec![],
                verified: true,
                likely_equivalent: None,
            }
        );
        let report = Report {
            package: "p".into(),
            sites: 1,
            findings: vec![finding],
            ..Report::default()
        };
        let text = render_text(&report, false);
        assert!(text.contains("INPUT GAP  src/lib.rs:1:26"), "{text}");
        assert!(
            text.contains("passes every test as: `age >= 19`, `age >= 20`  [re-run: tests pass]"),
            "{text}"
        );
        assert!(
            text.contains(
                "add a test with `age` = 18 if equality is reachable (the original gives true)"
            ),
            "{text}"
        );
        assert!(
            text.contains("p: 1 sites, 1 input gaps, 0 assertion gaps"),
            "{text}"
        );
        assert!(report.has_gaps());
    }

    #[test]
    fn exclusions_prioritize_unresolved_probes_and_count_both_overflows() {
        let skip = |reason| {
            SkippedSite::new(
                Location {
                    file: "lib.rs".into(),
                    line: 2,
                    column: 1,
                    code: "flag".into(),
                    ..Default::default()
                },
                (2, 5),
                reason,
                None,
            )
        };
        let mut skipped = vec![skip(SkipReason::ProbeReplacedBySourceRebuild); 6];
        skipped.push(skip(SkipReason::ProbeCompileError));
        let rejected = UnviableEdit {
            edit: CandidateEdit {
                file: "lib.rs".into(),
                line: 3,
                column: 1,
                start: 8,
                end: 9,
                before: "x".into(),
                replacement: String::new(),
            },
            diagnostic: None,
        };
        let mut text = String::new();
        render_exclusions(
            &Report {
                skipped,
                unviable_edits: vec![rejected; 8],
                ..Default::default()
            },
            &mut text,
        );
        assert_eq!(text.lines().count(), 11);
        assert_eq!(text.matches("-> (delete)").count(), 5);
        assert!(text.lines().nth(5).unwrap().contains("probe_compile_error"));
        assert!(text.ends_with("(5 more in --json)\n"));
    }

    #[test]
    fn skipped_text_matrix() {
        for row in include_str!("../tests/data/skip-text.pict.tsv")
            .lines()
            .skip(1)
        {
            let [reason, diagnostic, count]: [&str; 3] =
                row.split('\t').collect::<Vec<_>>().try_into().unwrap();
            let reason = SkipReason::ALL
                .into_iter()
                .find(|r| r.as_str() == reason)
                .unwrap();
            let count = count.parse::<usize>().unwrap();
            let diag = match diagnostic {
                "none" => None,
                "ordinary" => Some("error[E0308]: mismatched types".into()),
                "controls" => Some("error[E0308]: bad\nFORGED\x1b[31m".into()),
                _ => unreachable!(),
            };
            let entry = SkippedSite::new(
                Location {
                    file: "src/storage.rs".into(),
                    line: 6781,
                    column: 14,
                    code: "!query.trailing || *name != prefix".into(),
                    ..Default::default()
                },
                (6781, 50),
                reason,
                diag,
            );
            let report = Report {
                skipped: vec![entry; count],
                ..Default::default()
            };
            let output = render_text(&report, false);
            assert_eq!(
                output.matches("src/storage.rs:6781:14").count(),
                count.min(5),
                "{row}: {output}"
            );
            assert!(
                output.contains(reason.as_str()) && output.contains("!query.trailing"),
                "{output}"
            );
            assert_eq!(output.contains("error[E0308]"), diagnostic != "none");
            assert_eq!(output.contains("1 more in --json"), count == 6);
            assert!(!output.contains("\nFORGED") && !output.contains('\x1b'));
        }
    }

    #[test]
    fn tuple_equality_is_an_unverified_input_condition() {
        let site = site_of(
            "fn f(at:u32, index:u32, boundary:(u32,u32)) -> bool { (at, index) < boundary }",
        );
        let mut obs = Obs::of_rel(crate::plan::Rel::Less);
        obs.merge(&Obs::of_rel(crate::plan::Rel::Greater));
        let gap = InputGap::EqualNeverObserved {
            flipped: CmpOp::Le,
            float_gap: None,
            never_equal: false,
            flip_left_out: false,
        };
        for verified in [false, true] {
            let finding = input_gap_finding("runtime.rs", &site, &gap, &obs, verified).unwrap();
            assert!(finding.likely_equivalent().is_none());
            let json = serde_json::to_value(&finding).unwrap();
            assert!(
                json["add_tests"][0]
                    .as_str()
                    .unwrap()
                    .contains("if equality is reachable"),
                "{json}"
            );
            let report = Report {
                findings: vec![finding],
                ..Default::default()
            };
            for text in [render_text(&report, false), render_markdown(&report, false)] {
                assert!(
                    text.contains("if equality is reachable") && text.contains("boundary"),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn other_gap_kinds() {
        let site = site_of("fn f(a: f64, b: f64) -> bool { a < b }");
        let mut obs = Obs::of_rel(crate::plan::Rel::Less);
        obs.merge(&Obs::of_rel(crate::plan::Rel::Greater));
        let gap = InputGap::EqualNeverObserved {
            flipped: CmpOp::Le,
            float_gap: None,
            never_equal: false,
            flip_left_out: false,
        };
        let Some(Finding::InputGap {
            survivors,
            add_tests,
            observed,
            ..
        }) = input_gap_finding("f.rs", &site, &gap, &obs, false)
        else {
            panic!()
        };
        assert_eq!(survivors, ["`a <= b`"]);
        assert_eq!(
            add_tests,
            [
                "`a` equal to `b` if equality is reachable (the original gives false, the mutant true)"
            ]
        );
        assert_eq!(observed, None);

        let Some(Finding::InputGap {
            survivors,
            add_tests,
            ..
        }) = input_gap_finding(
            "f.rs",
            &site,
            &InputGap::OneSided { always: true },
            &obs,
            false,
        )
        else {
            panic!()
        };
        assert_eq!(survivors, ["`true`"]);
        assert_eq!(add_tests, ["an input that makes `a < b` false"]);

        assert_eq!(
            input_gap_finding("f.rs", &site, &InputGap::Unreached, &obs, false),
            None
        );
    }

    #[test]
    fn float_gap_finding() {
        let site = site_of("fn f(celsius: f64) -> bool { celsius > 30.5 }");
        let mut obs = Obs::of_f(-20.5);
        obs.merge(&Obs::of_f(9.5));
        let gap = InputGap::EqualNeverObserved {
            flipped: CmpOp::Ge,
            float_gap: obs.float_gap(),
            never_equal: false,
            flip_left_out: false,
        };
        let Some(Finding::InputGap {
            survivors,
            add_tests,
            observed,
            survivor_count,
            ..
        }) = input_gap_finding("f.rs", &site, &gap, &obs, true)
        else {
            panic!()
        };
        assert_eq!(
            survivors,
            [
                "`celsius >= 30.5`",
                "`celsius > 35.25`",
                "`celsius > 20.25`"
            ]
        );
        assert_eq!(survivor_count, 3);
        assert_eq!(
            add_tests,
            [
                "`celsius` equal to `30.5` if equality is reachable (the original gives false, the mutant true)"
            ]
        );
        assert_eq!(
            observed.as_deref(),
            Some(
                "nearest values the tests passed: `celsius` = 10.0, 40.0; any threshold between them passes"
            )
        );

        let lhs = site_of("fn f(x: f32) -> bool { 1.5_f32 <= x }");
        assert_eq!(describe(&lhs, Mutation::ShiftF(0.25)), "`1.25 <= x`");
        let none = site_of("fn f(x: f64, y: f64) -> bool { x < y }");
        assert_eq!(describe(&none, Mutation::ShiftF(0.5)), "`x < y + 0.5`");
        assert_eq!(describe(&none, Mutation::ShiftF(-0.5)), "`x < y - 0.5`");
        let finding = input_gap_finding(
            "f.rs",
            &none,
            &InputGap::EqualNeverObserved {
                flipped: CmpOp::Le,
                float_gap: Some((-1.0, 2.0)),
                never_equal: false,
                flip_left_out: false,
            },
            &obs,
            false,
        );
        let Some(Finding::InputGap { observed, .. }) = finding else {
            panic!()
        };
        assert_eq!(
            observed.as_deref(),
            Some("nearest values the tests passed: `x` - `y` = -1.0, 2.0")
        );

        assert_eq!(float_literal("30.5"), Some(30.5));
        assert_eq!(float_literal("-1e3"), Some(-1000.0));
        assert_eq!(float_literal("1_000.5f64"), Some(1000.5));
        assert_eq!(float_literal("limit"), None);
        assert_eq!(float_literal("x1"), None);
        assert_eq!(float_literal("1x"), None);
        assert_eq!(float_literal("-x"), None);
        assert_eq!(float_literal("-2.5"), Some(-2.5));
        assert_eq!(float_literal("e"), None);
        // Nothing is rounded away: a tiny shift stays visible.
        assert_eq!(show_float(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(show_float(1e-10), "1e-10");
        assert_eq!(show_float(10.0), "10.0");
        assert_eq!(show_float(35.25), "35.25");
        // A shift that does not change the literal is not listed as a mutant.
        let big = site_of("fn f(x: f64) -> bool { x > 1e300 }");
        let tiny = InputGap::EqualNeverObserved {
            flipped: CmpOp::Ge,
            float_gap: Some((-2e-300, 2e-300)),
            never_equal: false,
            flip_left_out: false,
        };
        let Some(Finding::InputGap { survivors, .. }) =
            input_gap_finding("f.rs", &big, &tiny, &obs, true)
        else {
            panic!()
        };
        assert_eq!(survivors, ["`x >= 1e300`"]);
    }

    /// Inside `if a != b` the operands are never equal: the finding names only the float
    /// shifts, and asks for differences that can occur, not for equal operands.
    #[test]
    fn a_float_gap_of_operands_that_are_never_equal_asks_for_no_equal_operands() {
        let mut obs = Obs::of_f(-2.0);
        obs.merge(&Obs::of_f(2.0));
        let gap = |never_equal| InputGap::EqualNeverObserved {
            flipped: CmpOp::Ge,
            float_gap: Some((-2.0, 2.0)),
            never_equal,
            flip_left_out: false,
        };
        let none = site_of("fn f(a: f64, b: f64) -> bool { a > b }");
        let Some(Finding::InputGap {
            survivors,
            survivor_count,
            add_tests,
            ..
        }) = input_gap_finding("f.rs", &none, &gap(true), &obs, true)
        else {
            panic!()
        };
        assert_eq!(survivors, ["`a > b + 1.0`", "`a > b - 1.0`"]);
        assert_eq!(survivor_count, 2);
        assert_eq!(
            add_tests,
            [
                "`a` - `b` = 0.5 (the original gives true)",
                "`a` - `b` = -0.5 (the original gives false)",
            ]
        );
        // A literal: the value of the other operand.
        let rhs = site_of("fn f(t: f64) -> bool { t > 30.5 }");
        let Some(Finding::InputGap { add_tests, .. }) =
            input_gap_finding("f.rs", &rhs, &gap(true), &obs, true)
        else {
            panic!()
        };
        assert_eq!(
            add_tests,
            [
                "`t` = 31.0 (the original gives true)",
                "`t` = 30.0 (the original gives false)",
            ]
        );
        let lhs = site_of("fn f(t: f64) -> bool { 30.5 < t }");
        let Some(Finding::InputGap { add_tests, .. }) =
            input_gap_finding("f.rs", &lhs, &gap(true), &obs, true)
        else {
            panic!()
        };
        assert_eq!(
            add_tests,
            [
                "`t` = 30.0 (the original gives false)",
                "`t` = 31.0 (the original gives true)",
            ]
        );
        // Without the mark, equal operands are what to ask for, as before.
        let Some(Finding::InputGap { add_tests, .. }) =
            input_gap_finding("f.rs", &none, &gap(false), &obs, true)
        else {
            panic!()
        };
        assert_eq!(
            add_tests,
            [
                "`a` equal to `b` if equality is reachable (the original gives false, the mutant true)"
            ]
        );
        // Nothing left that is a mutant: no finding.
        let bare = InputGap::EqualNeverObserved {
            flipped: CmpOp::Ge,
            float_gap: None,
            never_equal: true,
            flip_left_out: false,
        };
        assert_eq!(input_gap_finding("f.rs", &none, &bare, &obs, true), None);
        // On the smallest floats half a shift rounds to zero: the difference asked for
        // is the shift itself then, never zero, which the guard rules out.
        let tiny = f64::from_bits(2);
        let mut obs = Obs::of_f(-tiny);
        obs.merge(&Obs::of_f(tiny));
        let subnormal = InputGap::EqualNeverObserved {
            flipped: CmpOp::Ge,
            float_gap: Some((-tiny, tiny)),
            never_equal: true,
            flip_left_out: false,
        };
        let Some(Finding::InputGap {
            survivor_count,
            add_tests,
            ..
        }) = input_gap_finding("f.rs", &none, &subnormal, &obs, true)
        else {
            panic!("a shift of the least float is a mutant here")
        };
        assert_eq!(add_tests.len() as u128, survivor_count, "{add_tests:?}");
        for asked in &add_tests {
            let value = asked
                .split(" = ")
                .nth(1)
                .and_then(|rest| rest.split(' ').next())
                .expect(asked);
            let d: f64 = value.parse().expect(asked);
            assert!(d != 0.0 && -tiny < d && d < tiny, "{asked}");
        }
    }

    /// Where no test was on one side the literal can move as far as it likes there: a step,
    /// or a larger one where a step rounds back onto it. One shift is given for each side.
    #[test]
    fn a_float_literal_tested_on_one_side_moves_away_from_the_tests() {
        let below = f64::from_bits(1.0f64.to_bits() - 1) - 1.0;
        let above = f64::from_bits(1.0f64.to_bits() + 1) - 1.0;
        for (source, tested, expected) in [
            (
                "fn f(x: f64) -> bool { x < 1.0 }",
                (below, f64::INFINITY),
                "`x < 2.0`",
            ),
            (
                "fn f(x: f64) -> bool { x > 1.0 }",
                (f64::NEG_INFINITY, above),
                "`x > 0.0`",
            ),
            (
                "fn f(x: f64) -> bool { x < 1e18 }",
                (-128.0, f64::INFINITY),
                "`x < 1.000000000001e30`",
            ),
        ] {
            let site = site_of(source);
            let SiteKind::Cmp { op, .. } = &site.kind else {
                panic!()
            };
            let gap = InputGap::EqualNeverObserved {
                flipped: op.flip_eq().unwrap(),
                float_gap: Some(tested),
                never_equal: false,
                flip_left_out: true,
            };
            let seen = if tested.0.is_finite() {
                tested.0
            } else {
                tested.1
            };
            let Some(Finding::InputGap {
                survivors,
                survivor_count,
                add_tests,
                ..
            }) = input_gap_finding("f.rs", &site, &gap, &Obs::of_f(seen), true)
            else {
                panic!("{source}: the literal can move")
            };
            assert_eq!(survivors[0], expected, "{source}");
            assert_eq!(survivors.len() as u128, survivor_count, "{source}");
            assert!(survivors.len() <= 2, "{source}: {survivors:?}");
            assert_eq!(add_tests.len(), survivors.len(), "{source}");
            assert!(
                add_tests[0].starts_with("`x` = "),
                "{source}: {add_tests:?}"
            );
        }
    }

    /// The mutants that go to the runner are those that the finding names, one for one: a
    /// step that does not move the literal, or a second one the same way, is neither.
    #[test]
    fn the_float_shifts_that_are_run_are_those_that_are_named() {
        let inf = f64::INFINITY;
        for (ty, op, literal, range, expected) in [
            ("f64", "<", "1.0", (-0.5, inf), &[1.0, -0.25][..]),
            // Half of the nearest difference rounds back onto the literal.
            ("f64", "<", "1e18", (-128.0, inf), &[1e30]),
            ("f32", "<", "1.0_f32", (-0.5, inf), &[1.0, -0.25]),
            // A step is less than half the distance between two `f32` there.
            ("f32", "<", "1e10_f32", (-4096.0, inf), &[1e30, -2048.0]),
            // Steps further than this one leave the type.
            ("f32", "<", "1e38_f32", (-inf, 0.0), &[-(2f64.powi(104))]),
            // The type is that of the other operand where the literal has no suffix.
            ("f32", "<", "100000000.0", (-inf, 0.0), &[-1e30]),
            ("f32", "<", "1e38", (-inf, 0.0), &[-(2f64.powi(104))]),
            ("f32", ">", "(-1e38)", (0.0, inf), &[2f64.powi(104)]),
            ("f64", ">", "1.7e308", (0.0, inf), &[2f64.powi(971)]),
            ("f64", "<", "0.0", (-inf, 0.0), &[-1.0]),
            ("f64", ">=", "0.0", (-inf, 0.0), &[-1.0]),
            ("f64", "<=", "0.0", (0.0, inf), &[1.0]),
        ] {
            let source = format!("fn f(x: {ty}) -> bool {{ x {op} {literal} }}");
            let site = site_of(&source);
            let SiteKind::Cmp { op, .. } = &site.kind else {
                panic!()
            };
            let compared = (ty == "f32").then_some(Compared::Single);
            let beside_equal = range.0 == 0.0 || range.1 == 0.0;
            let gap = InputGap::EqualNeverObserved {
                flipped: op.flip_eq().unwrap(),
                float_gap: Some(range),
                never_equal: beside_equal,
                flip_left_out: !beside_equal,
            };
            let seen = if beside_equal {
                0.0
            } else {
                range.0.max(-f64::MAX)
            };
            let (finding, run) =
                input_gap_and_survivors("f.rs", &site, &gap, &Obs::of_f(seen), true, compared)
                    .expect("the literal can move");
            assert_eq!(
                run,
                (expected.iter().copied().map(Mutation::ShiftF)).collect::<Vec<_>>(),
                "{source}"
            );
            assert!(run.len() < gap.survivors().len(), "{source}");
            let named: Vec<String> = run
                .iter()
                .map(|m| describe_within(&site, *m, compared))
                .collect();
            assert_eq!(finding.survivors(), named, "{source}");
            let Finding::InputGap {
                survivor_count,
                add_tests,
                ..
            } = &finding
            else {
                panic!("{finding:?}")
            };
            assert_eq!(*survivor_count, run.len() as u128, "{source}");
            assert_eq!(add_tests.len(), run.len(), "{source}");
        }
    }

    #[test]
    fn rules_are_shown_as_the_options_that_choose_them() {
        let analysis = Analysis {
            rules: vec!["float-literal".into(), "match-arm".into()],
            exclude_rules: vec!["loop-control".into(), "set-member".into()],
            ..Analysis::default()
        };
        assert_eq!(
            active_scope_filters(&analysis),
            [
                "--rule float-literal --rule match-arm",
                "--exclude-rule loop-control --exclude-rule set-member"
            ]
        );
    }

    #[test]
    fn a_swap_between_one_expression_and_itself_is_no_gap() {
        for (source, differs) in [
            ("fn f(a: bool) -> bool { a && a }", false),
            ("fn f(a: bool) -> bool { a && (a) }", false),
            ("fn f(a: bool) -> bool { ((a)) || a }", false),
            ("fn f(a: bool, b: bool) -> bool { a && (b) }", true),
            (
                "fn f(a: bool) -> bool { a // one\n && ( a /* two */ ) }",
                false,
            ),
            ("fn f(a: X, b: X) -> bool { ((a) == (b)) && (a) }", true),
            (
                "fn f(a: X, b: X) -> bool { a // one\n == b && (a // one == b\n) }",
                true,
            ),
        ] {
            let site = site_of(source);
            assert_eq!(
                logic_swap_gap_finding("f.rs", &site, true).is_some(),
                differs,
                "{source}"
            );
        }
    }

    /// Next to a literal the value asked for is an operand value: half a shift that
    /// moves the literal by one step rounds back onto the literal, which the guard rules
    /// out; the shift itself is then asked for. A shift that rounds the literal onto
    /// itself, in the type of the literal, is no mutant.
    #[test]
    fn a_float_gap_next_to_a_literal_asks_for_operand_values_that_can_be() {
        let up = |v: f64| f64::from_bits(v.to_bits() + 1);
        let down = |v: f64| f64::from_bits(v.to_bits() - 1);
        // `x > 1.0`, tested at the float below 1.0 and two steps above it.
        let (lo, hi) = (down(1.0) - 1.0, up(up(1.0)) - 1.0);
        let mut obs = Obs::of_f(lo);
        obs.merge(&Obs::of_f(hi));
        let gap = InputGap::EqualNeverObserved {
            flipped: CmpOp::Ge,
            float_gap: Some((lo, hi)),
            never_equal: true,
            flip_left_out: false,
        };
        let site = site_of("fn f(x: f64) -> bool { x > 1.0 }");
        let Some(Finding::InputGap {
            survivors,
            survivor_count,
            add_tests,
            ..
        }) = input_gap_finding("f.rs", &site, &gap, &obs, true)
        else {
            panic!("a shift by one step is a mutant")
        };
        assert_eq!(survivors, ["`x > 1.0000000000000002`"]);
        assert_eq!(survivor_count, 1);
        assert_eq!(
            add_tests,
            ["`x` = 1.0000000000000002 (the original gives true)"]
        );
        // The same with the literal on the left.
        let site = site_of("fn f(x: f64) -> bool { 1.0 < x }");
        let gap_lhs = InputGap::EqualNeverObserved {
            flipped: CmpOp::Le,
            float_gap: Some((-hi, -lo)),
            never_equal: true,
            flip_left_out: false,
        };
        let mut obs_lhs = Obs::of_f(-hi);
        obs_lhs.merge(&Obs::of_f(-lo));
        let Some(Finding::InputGap { add_tests, .. }) =
            input_gap_finding("f.rs", &site, &gap_lhs, &obs_lhs, true)
        else {
            panic!("a shift by one step is a mutant")
        };
        assert_eq!(
            add_tests,
            ["`x` = 1.0000000000000002 (the original gives true)"]
        );
        // An `f32` literal, tested at both of its neighbours: no `f32` lies between them
        // but the literal, so no moved literal is a mutant.
        let (lo, hi) = (
            f64::from(f32::from_bits(1.0f32.to_bits() - 1)) - 1.0,
            f64::from(f32::from_bits(1.0f32.to_bits() + 1)) - 1.0,
        );
        let mut obs = Obs::of_f(lo);
        obs.merge(&Obs::of_f(hi));
        let gap = InputGap::EqualNeverObserved {
            flipped: CmpOp::Ge,
            float_gap: Some((lo, hi)),
            never_equal: true,
            flip_left_out: false,
        };
        let site = site_of("fn f(x: f32) -> bool { x > 1.0_f32 }");
        assert_eq!(input_gap_finding("f.rs", &site, &gap, &obs, true), None);
        // Outside a guard the operator with the other treatment of "equal" is left.
        let open = InputGap::EqualNeverObserved {
            flipped: CmpOp::Ge,
            float_gap: Some((lo, hi)),
            never_equal: false,
            flip_left_out: false,
        };
        let Some(Finding::InputGap { survivors, .. }) =
            input_gap_finding("f.rs", &site, &open, &obs, true)
        else {
            panic!()
        };
        assert_eq!(survivors, ["`x >= 1.0_f32`"]);
    }

    /// The value of a printed float threshold or suggestion, read back in the type of the
    /// literal (`f32` for an `f32` literal), as a user who copies it would.
    fn read_back(text: &str, single: bool) -> f64 {
        if single {
            f64::from(text.parse::<f32>().expect(text))
        } else {
            text.parse::<f64>().expect(text)
        }
    }

    /// What is printed is what was checked: the moved literal of each survivor and the
    /// value asked for, read back in the literal's type, are told apart as the check
    /// said, for every literal and every pair of tested values a few steps around it.
    #[test]
    fn a_printed_float_survivor_is_told_apart_by_the_printed_value() {
        let mut checked = 0u32;
        for single in [true, false] {
            let step = |v: f64, n: i64| {
                if single {
                    f64::from(f32::from_bits(((v as f32).to_bits() as i64 + n) as u32))
                } else {
                    f64::from_bits((v.to_bits() as i64 + n) as u64)
                }
            };
            for literal in ["0.3", "1.0", "0.1", "250.75", "1e-3"] {
                let text = if single {
                    format!("{literal}_f32")
                } else {
                    literal.to_string()
                };
                let k = read_back(literal, single);
                for (op, sym, flipped) in
                    [(CmpOp::Ge, ">=", CmpOp::Gt), (CmpOp::Gt, ">", CmpOp::Ge)]
                {
                    for below in 1..=4_i64 {
                        for above in 1..=4_i64 {
                            let (lo, hi) = (step(k, -below) - k, step(k, above) - k);
                            let mut obs = Obs::of_f(lo);
                            obs.merge(&Obs::of_f(hi));
                            let gap = InputGap::EqualNeverObserved {
                                flipped,
                                float_gap: Some((lo, hi)),
                                never_equal: true,
                                flip_left_out: false,
                            };
                            let ty = if single { "f32" } else { "f64" };
                            let site =
                                site_of(&format!("fn f(x: {ty}) -> bool {{ x {sym} {text} }}"));
                            let ctx = format!("x {sym} {text} -{below} +{above}");
                            let Some(Finding::InputGap {
                                survivors,
                                add_tests,
                                ..
                            }) = input_gap_finding("f.rs", &site, &gap, &obs, true)
                            else {
                                continue;
                            };
                            assert_eq!(
                                survivors.len(),
                                add_tests.len(),
                                "{ctx}: {survivors:?} {add_tests:?}"
                            );
                            for (survivor, asked) in survivors.iter().zip(&add_tests) {
                                let threshold = survivor
                                    .trim_matches('`')
                                    .rsplit(' ')
                                    .next()
                                    .map(|t| read_back(t, single))
                                    .expect(survivor);
                                let value = asked
                                    .split(" = ")
                                    .nth(1)
                                    .and_then(|rest| rest.split(' ').next())
                                    .map(|t| read_back(t, single))
                                    .expect(asked);
                                let original = op.eval_rel(rel_f(value - k));
                                let mutant = op.eval_rel(rel_f(value - threshold));
                                assert!(value != k, "{ctx}: {asked}");
                                assert_ne!(original, mutant, "{ctx}: {survivor} by {asked}");
                                assert!(
                                    asked.contains(&format!("the original gives {original}")),
                                    "{ctx}: {asked}"
                                );
                                checked += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 50, "{checked}");
        // The case of the review: `x >= 0.3_f32`, tested one step below and three above.
        let k = f64::from(0.3_f32);
        let step = |n: i64| f64::from(f32::from_bits((0.3_f32.to_bits() as i64 + n) as u32));
        let (lo, hi) = (step(-1) - k, step(3) - k);
        let mut obs = Obs::of_f(lo);
        obs.merge(&Obs::of_f(hi));
        let gap = InputGap::EqualNeverObserved {
            flipped: CmpOp::Gt,
            float_gap: Some((lo, hi)),
            never_equal: true,
            flip_left_out: false,
        };
        let site = site_of("fn f(x: f32) -> bool { x >= 0.3_f32 }");
        let Some(Finding::InputGap {
            survivors,
            add_tests,
            ..
        }) = input_gap_finding("f.rs", &site, &gap, &obs, true)
        else {
            panic!("a shift by two steps is a mutant")
        };
        assert_eq!(survivors, ["`x >= 0.30000007`"]);
        assert_eq!(add_tests, ["`x` = 0.30000004 (the original gives true)"]);
    }

    /// The type that the tests' run saw decides, where the literal has no suffix: neither
    /// a neighbour in `f64` nor its rounding error is shown for an `f32`.
    #[test]
    fn a_literal_inferred_to_be_f32_is_reported_as_one() {
        let k = f64::from(0.1_f32);
        let up = f64::from(f32::from_bits(0.1_f32.to_bits() + 2));
        let mut obs = Obs::of_f(-k);
        obs.merge(&Obs::of_f(up - k));
        let gap = InputGap::EqualNeverObserved {
            flipped: CmpOp::Le,
            float_gap: Some((-k, up - k)),
            never_equal: false,
            flip_left_out: true,
        };
        let shown = |compared| {
            let site = site_of("fn f(x: f32) -> bool { x < (0.1) }");
            let finding =
                input_gap_finding_within("f.rs", &site, &gap, &obs, true, compared).unwrap();
            let Finding::InputGap {
                at,
                survivors,
                add_tests,
                observed,
                ..
            } = finding
            else {
                panic!()
            };
            (survivors, add_tests, observed.unwrap(), at.origin.earlier)
        };
        let (survivors, add_tests, observed, earlier) = shown(Some(Compared::Single));
        assert_eq!(survivors, ["`x < 0.10000001`", "`x < 0.05`"]);
        assert_eq!(
            add_tests,
            [
                "`x` = 0.1 (the original gives false)",
                "`x` = 0.075 (the original gives true)"
            ]
        );
        assert!(observed.contains("`x` = 0.0, 0.10000002;"), "{observed}");
        // What was accepted under the wording of the source alone is the same mutant.
        assert_eq!(earlier.len(), 2);
        assert!(shown(None).3.is_empty());
    }

    fn rel_f(d: f64) -> crate::plan::Rel {
        use crate::plan::Rel;
        if d < 0.0 {
            Rel::Less
        } else if d == 0.0 {
            Rel::Equal
        } else if d > 0.0 {
            Rel::Greater
        } else {
            Rel::Unordered
        }
    }

    #[test]
    fn logic_and_arithmetic_findings() {
        let and = site_of("fn f(a: bool, b: bool) -> bool { a && b }");
        assert_eq!(describe(&and, Mutation::LogicSwap), "`a || b`");
        assert_eq!(describe(&and, Mutation::LogicDropRhs), "`a && { b; true }`");
        assert_eq!(
            describe(&or_site(), Mutation::LogicDropRhs),
            "`a || { b; false }`"
        );
        assert_eq!(describe(&and, Mutation::LogicDropLhs), "`{ a; b }`");
        let or = site_of("fn f(a: bool, b: bool) -> bool { a || b }");
        assert_eq!(describe(&or, Mutation::LogicSwap), "`a && b`");
        let advice = |site: &Site, gap| match logic_gap_finding("f.rs", site, gap, true) {
            Some(Finding::InputGap {
                survivors,
                add_tests,
                ..
            }) => (survivors[0].clone(), add_tests[0].clone()),
            _ => panic!(),
        };
        assert_eq!(
            advice(&and, LogicGap::RhsNeverDecides),
            (
                "`a && { b; true }`".into(),
                "a case where `a` is true and `b` is false".into()
            )
        );
        assert_eq!(
            advice(&and, LogicGap::LhsNeverDecides),
            ("`{ a; b }`".into(), "a case where `a` is false".into())
        );
        assert_eq!(
            advice(&or, LogicGap::RhsNeverDecides),
            (
                "`a || { b; false }`".into(),
                "a case where `a` is false and `b` is true".into()
            )
        );
        assert_eq!(
            advice(&or, LogicGap::LhsNeverDecides),
            ("`{ a; b }`".into(), "a case where `a` is true".into())
        );
        assert_eq!(
            logic_gap_finding("f.rs", &and, LogicGap::Unreached, true),
            None
        );
        assert_eq!(
            arith_gap_finding("f.rs", &and, Mutation::ArithSwap, true),
            None
        );

        let add = site_of("fn f(total: u32, fee: u32) -> u32 { total + fee }");
        assert_eq!(describe(&add, Mutation::ArithSwap), "`total - fee`");
        let Some(Finding::InputGap {
            survivors,
            add_tests,
            ..
        }) = arith_gap_finding("f.rs", &add, Mutation::ArithSwap, true)
        else {
            panic!()
        };
        assert_eq!(
            (survivors[0].as_str(), add_tests[0].as_str()),
            ("`total - fee`", "`fee` other than 0")
        );
        let mul = site_of("fn f(n: u32, scale: u32) -> u32 { n * scale }");
        let Some(Finding::InputGap {
            survivors,
            add_tests,
            ..
        }) = arith_gap_finding("f.rs", &mul, Mutation::ArithSwap, true)
        else {
            panic!()
        };
        assert_eq!(survivors[0], "`n / scale`");
        assert_eq!(
            add_tests[0],
            "operands for which `n * scale` and `n / scale` differ"
        );
        let assign = Site {
            kind: assign_kind(),
            ..add.clone()
        };
        assert_eq!(describe(&assign, Mutation::ArithSwap), "`*total -= fee`");
        let Some(Finding::InputGap { add_tests, .. }) =
            arith_gap_finding("f.rs", &assign, Mutation::ArithSwap, true)
        else {
            panic!()
        };
        assert_eq!(add_tests[0], "`fee` other than 0");
        let shift = Site {
            kind: SiteKind::Arith {
                op: ArithOp::Shl,
                assign: true,
                lhs: "bits".into(),
                rhs: "n".into(),
                gap: (0, 0),
                local_types: vec![],
                shadowed_prims: vec![],
                cast_probes: vec![],
            },
            ..assign.clone()
        };
        assert_eq!(describe(&shift, Mutation::ArithSwap), "`bits >>= n`");
        let Some(Finding::InputGap { add_tests, .. }) =
            arith_gap_finding("f.rs", &shift, Mutation::ArithSwap, true)
        else {
            panic!()
        };
        assert_eq!(
            add_tests[0],
            "operands for which `bits <<= n` and `bits >>= n` differ"
        );

        let not = Site {
            kind: SiteKind::Not {
                bang: (0, 1),
                operand: "is_ready(x)".into(),
                needs_space: false,
            },
            ..assign.clone()
        };
        assert_eq!(describe(&not, Mutation::DropNot), "`is_ready(x)`");
        let ret = Site {
            kind: SiteKind::Return {
                name: "is_ready".into(),
                option: None,
                sole_expr: None,
            },
            ..assign.clone()
        };
        assert_eq!(
            describe(&ret, Mutation::Const(true)),
            "`is_ready` returning `true`"
        );
        let Some(Finding::InputGap {
            survivors,
            add_tests,
            ..
        }) = return_gap_finding("f.rs", &ret, false, true)
        else {
            panic!()
        };
        assert_eq!(survivors[0], "`is_ready` returning `false`");
        assert_eq!(add_tests[0], "a case where `is_ready` returns true");
        assert_eq!(return_gap_finding("f.rs", &not, false, true), None);

        let find = Site {
            kind: SiteKind::Return {
                name: "find".into(),
                option: Some("Option<&str>".into()),
                sole_expr: None,
            },
            ..assign.clone()
        };
        assert_eq!(
            describe(&find, Mutation::Const(false)),
            "`find` returning `None`"
        );
        let Some(Finding::InputGap { add_tests, .. }) =
            return_gap_finding("f.rs", &find, false, true)
        else {
            panic!()
        };
        assert_eq!(add_tests[0], "a case where `find` returns `Some`");
        let range = Site {
            kind: SiteKind::Range {
                inclusive: false,
                lhs: "0".into(),
                rhs: "n".into(),
                gap: (0, 0),
                index: None,
            },
            ..assign.clone()
        };
        assert_eq!(describe(&range, Mutation::RangeEnd), "`0..=n`");
        let closed = Site {
            kind: SiteKind::Range {
                inclusive: true,
                lhs: "1".into(),
                rhs: "n".into(),
                gap: (0, 0),
                index: None,
            },
            ..assign.clone()
        };
        assert_eq!(describe(&closed, Mutation::RangeEnd), "`1..n`");
        let arm = Site {
            kind: SiteKind::Arm {
                pattern: "Kind::Update { key, .. }".into(),
                guard: crate::instrument::ArmGuard::None(0),
                removal: (0, 0),
            },
            ..assign.clone()
        };
        assert_eq!(
            describe(&arm, Mutation::Delete),
            "remove the arm `Kind::Update { key, .. } => ..`"
        );

        let clamp = Site {
            kind: SiteKind::MinMax {
                max: true,
                receiver: "drift".into(),
                argument: "peak.get()".into(),
                call: (0, 0),
                close: (0, 0),
            },
            ..assign.clone()
        };
        assert_eq!(
            describe(&clamp, Mutation::MinMax),
            "`drift.min(peak.get())`"
        );
        let Some(Finding::InputGap { add_tests, .. }) = min_max_gap_finding("f.rs", &clamp, true)
        else {
            panic!()
        };
        assert_eq!(add_tests[0], "`drift` different from `peak.get()`");
        assert_eq!(min_max_gap_finding("f.rs", &assign, true), None);

        let end = Site {
            kind: SiteKind::SliceEnd {
                first: false,
                receiver: "self.items".into(),
                call: (0, 0),
                method: (0, 0),
            },
            ..assign.clone()
        };
        assert_eq!(describe(&end, Mutation::OtherEnd), "`self.items.first()`");
        let Some(Finding::InputGap { add_tests, .. }) = slice_end_gap_finding("f.rs", &end, true)
        else {
            panic!()
        };
        assert_eq!(
            add_tests[0],
            "`self.items` with two or more elements, the first different from the last"
        );
        assert_eq!(slice_end_gap_finding("f.rs", &clamp, true), None);

        let rem = site_of("fn f(n: u32, k: u32) -> u32 { n % k }");
        assert_eq!(describe(&rem, Mutation::ArithSwap), "`n / k`");
        assert_eq!(
            logic_gap_finding("f.rs", &add, LogicGap::RhsNeverDecides, true),
            None
        );
    }

    #[test]
    fn workspace_sarif_matches_the_individual_runs() {
        use serde_json::{Value, json};

        let report = Report {
            package: "zebra".into(),
            analysis: Analysis {
                package_path: "crates/zebra/".into(),
                ..Analysis::default()
            },
            findings: vec![Finding::Survivor {
                at: Location {
                    file: r#"src/"é".rs"#.into(),
                    line: 4,
                    column: 1,
                    id: "zebra|4".into(),
                    ..Location::default()
                },
                survivors: vec!["delete".into()],
                witness: None,
                change_since: None,
                advice: None,
                likely_equivalent: None,
            }],
            ..Report::default()
        };
        let empty = Report {
            package: "ant".into(),
            ..Report::default()
        };
        for reports in [
            &[][..],
            std::slice::from_ref(&report),
            &[report.clone(), empty],
        ] {
            let runs: Vec<_> = reports
                .iter()
                .map(|report| {
                    let mut single: Value = serde_json::from_str(&render_sarif(report)).unwrap();
                    let mut run = single["runs"][0].take();
                    assert!(run["properties"].get("package").is_none());
                    run["properties"]["package"] = json!(report.package);
                    // What a run of a workspace has beside that of a package alone.
                    run["automationDetails"] = json!({ "id": format!("tmt/{}/", report.package) });
                    run["invocations"] = json!([{ "executionSuccessful": true }]);
                    run
                })
                .collect();
            let old = json!({
                "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
                "version": "2.1.0",
                "runs": runs,
            });
            let workspace: Value =
                serde_json::from_str(&format!("{:#}", workspace_sarif(reports, &[]))).unwrap();
            assert_eq!(workspace, old);
        }
    }

    #[test]
    fn a_package_that_could_not_be_analysed_is_a_run_that_says_so() {
        use serde_json::Value;

        let analysed = Report {
            package: "ant".into(),
            ..Report::default()
        };
        let failed = [(
            "bee".to_string(),
            "the tests of `bee` fail: \"quoted\"\n".to_string(),
        )];
        let document: Value = serde_json::from_str(&format!(
            "{:#}",
            workspace_sarif(std::slice::from_ref(&analysed), &failed)
        ))
        .unwrap();
        let runs = document["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2);
        // Each run is told from the others, and the one that failed is not a clean one.
        assert_eq!(runs[0]["automationDetails"]["id"], "tmt/ant/");
        assert_eq!(runs[0]["invocations"][0]["executionSuccessful"], true);
        assert_eq!(runs[1]["automationDetails"]["id"], "tmt/bee/");
        assert_eq!(runs[1]["invocations"][0]["executionSuccessful"], false);
        assert_eq!(
            runs[1]["invocations"][0]["toolExecutionNotifications"][0]["message"]["text"],
            failed[0].1
        );
        assert_eq!(runs[1]["results"].as_array().unwrap().len(), 0);
        assert_eq!(runs[1]["tool"], runs[0]["tool"]);
        assert_eq!(runs[1]["properties"]["package"], "bee");
        // Only failures: still a document, with nothing passed off as analysed.
        let document: Value =
            serde_json::from_str(&format!("{:#}", workspace_sarif(&[], &failed))).unwrap();
        assert_eq!(document["runs"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_path_is_written_as_a_uri() {
        assert_eq!(sarif_uri("", "src/lib.rs").as_deref(), Some("src/lib.rs"));
        assert_eq!(
            sarif_uri("crates/a-b_c/", "src/x~1.rs").as_deref(),
            Some("crates/a-b_c/src/x~1.rs")
        );
        assert_eq!(
            sarif_uri("crates/a-b_c", "src/x~1.rs").as_deref(),
            Some("crates/a-b_c/src/x~1.rs")
        );
        // What a URI gives a meaning of its own, or does not allow, is written as bytes.
        assert_eq!(
            sarif_uri("my crate/", "a#b%c?.rs").as_deref(),
            Some("my%20crate/a%23b%25c%3F.rs")
        );
        assert_eq!(sarif_uri("", "src/é.rs").as_deref(), Some("src/%C3%A9.rs"));
        assert_eq!(
            sarif_uri_for("", r#"a\b"c.rs"#, false).as_deref(),
            Some("a%5Cb%22c.rs")
        );
        assert_eq!(
            sarif_uri_for("", r#"a\b"c.rs"#, true).as_deref(),
            Some("a/b%22c.rs")
        );
        // Safe dot segments normalize; escaping or non-relative paths are rejected.
        assert_eq!(
            sarif_uri_for("", "src/./sub/../lib.rs", false).as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(sarif_uri_for("", "/etc/passwd", false), None);
        assert_eq!(sarif_uri_for("", r"C:\foo\bar.rs", true), None);
        assert_eq!(sarif_uri_for("", "C:/foo/bar.rs", false), None);
        assert_eq!(sarif_uri_for("", r"\\server\share\foo.rs", true), None);
        assert_eq!(sarif_uri_for("", r"\\server\share\foo.rs", false), None);
        assert_eq!(sarif_uri_for("", r"\foo\bar.rs", true), None);
        assert_eq!(sarif_uri_for("", "../outside.rs", false), None);
        assert_eq!(
            sarif_uri_for("crates/a/", "../../../outside.rs", false),
            None
        );
        assert_eq!(
            sarif_uri_for("crates/a/", "../b/lib.rs", false).as_deref(),
            Some("crates/b/lib.rs")
        );
        let report = Report {
            analysis: Analysis {
                package_path: "my crate/".into(),
                ..Analysis::default()
            },
            findings: vec![Finding::Survivor {
                at: Location {
                    file: "src/a b.rs".into(),
                    line: 1,
                    column: 1,
                    ..Location::default()
                },
                survivors: vec![],
                witness: None,
                change_since: None,
                advice: None,
                likely_equivalent: None,
            }],
            ..Report::default()
        };
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&report)).unwrap();
        assert_eq!(
            sarif["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["artifactLocation"]
                ["uri"],
            "my%20crate/src/a%20b.rs"
        );
        assert_eq!(
            sarif_uri_for("", r#"a\b"c.rs"#, false).as_deref(),
            Some("a%5Cb%22c.rs")
        );
        assert_eq!(
            sarif_uri_for(r"crates\core\", r"src\lib.rs", true).as_deref(),
            Some("crates/core/src/lib.rs")
        );
    }

    #[test]
    fn findings_sort_by_path_and_position_in_input_order_for_ties() {
        let mut report = Report {
            findings: [
                ("z.rs", 1, 1, "1"),
                ("é.rs", 1, 1, "2"),
                ("a.rs", 2, 1, "3"),
                ("a.rs", 1, 3, "4"),
                ("a.rs", 1, 3, "5"),
                ("a.rs", 1, 1, "6"),
            ]
            .into_iter()
            .map(|(file, line, column, id)| Finding::Survivor {
                at: Location {
                    file: file.into(),
                    line,
                    column,
                    id: id.into(),
                    ..Location::default()
                },
                survivors: vec![],
                witness: None,
                change_since: None,
                advice: None,
                likely_equivalent: None,
            })
            .collect(),
            ..Report::default()
        };
        report.sort_findings();
        let ids: Vec<_> = report
            .findings
            .iter()
            .map(|finding| finding.at().id.as_str())
            .collect();
        assert_eq!(ids, ["6", "4", "5", "3", "1", "2"]);
    }

    #[test]
    fn collapsed_code_matches_the_previous_format() {
        // Pairwise combinations of character set, whitespace and normalized width.
        for (charset, spacing, width) in [
            ("ascii", "none", 17),
            ("ascii", "split", 100),
            ("ascii", "surrounded", 101),
            ("multibyte", "split", 101),
            ("ascii", "none", 4096),
            ("multibyte", "none", 97),
            ("multibyte", "surrounded", 0),
            ("multibyte", "surrounded", 17),
            ("multibyte", "surrounded", 4096),
            ("ascii", "split", 17),
            ("multibyte", "none", 100),
            ("multibyte", "none", 101),
            ("ascii", "surrounded", 97),
            ("ascii", "surrounded", 100),
            ("multibyte", "split", 97),
            ("ascii", "none", 0),
            ("multibyte", "split", 4096),
        ] {
            let glyph = if charset == "ascii" { "x" } else { "🦀" };
            let code = match spacing {
                "none" => glyph.repeat(width),
                "surrounded" => format!("\t{}\u{2003}\r\n", glyph.repeat(width)),
                _ => format!(
                    "{}\u{2003}\r\n {}",
                    glyph.repeat(width / 2),
                    glyph.repeat(width - width / 2 - 1),
                ),
            };
            let normalized = code.split_whitespace().collect::<Vec<_>>().join(" ");
            let expected = if normalized.chars().count() > 100 {
                format!("{}...", normalized.chars().take(97).collect::<String>())
            } else {
                normalized
            };
            assert_eq!(one_line(&code), expected, "{charset} {spacing} {width}");
        }

        // The last visible character can itself be the space between two words.
        let code = format!("{}\n{}", "x".repeat(96), "y".repeat(4096));
        assert_eq!(one_line(&code), format!("{} ...", "x".repeat(96)));
        let code = format!("{}\n{}", "x".repeat(100), " ".repeat(4096));
        assert_eq!(one_line(&code), "x".repeat(100));
    }

    #[test]
    fn long_code_is_shortened() {
        let exactly_100 = "x".repeat(100);
        assert_eq!(one_line(&exactly_100), exactly_100);
        let shortened = one_line(&"x".repeat(101));
        assert_eq!(shortened, format!("{}...", "x".repeat(97)));
        assert_eq!(one_line("a\n   b"), "a b");
    }

    #[test]
    fn timeout_rechecks_are_in_the_json_only_when_there_were_any() {
        let none = serde_json::to_value(Report::default()).unwrap();
        assert!(none.get("timeout_rechecks").is_none(), "{none}");
        let report = Report {
            timeout_rechecks: TimeoutRechecks {
                first_pass: 3,
                confirmed: 1,
                recovered: 2,
                unconfirmed: 0,
            },
            ..Report::default()
        };
        assert_eq!(
            serde_json::to_value(&report).unwrap()["timeout_rechecks"],
            serde_json::json!({"first_pass": 3, "confirmed": 1, "recovered": 2, "unconfirmed": 0})
        );
    }

    #[test]
    fn at_most_three_survivors_are_listed_nearest_first() {
        let site = site_of("fn f(a: i64) -> bool { a >= 10 }");
        let obs = Obs::default();
        let survivors = |min_shift, max_shift| {
            let gap = InputGap::Boundary {
                min_shift,
                max_shift,
                missing: vec![0],
                same: (0, 0),
            };
            match input_gap_finding("f.rs", &site, &gap, &obs, false) {
                Some(Finding::InputGap {
                    survivors,
                    survivor_count,
                    ..
                }) => (survivors, survivor_count),
                _ => panic!(),
            }
        };
        assert_eq!(
            survivors(-9, 9),
            (
                vec!["`a >= 11`".into(), "`a >= 9`".into(), "`a >= 12`".into()],
                18
            )
        );
        assert_eq!(survivors(-1, 0), (vec!["`a >= 9`".into()], 1));
        assert_eq!(survivors(0, 1), (vec!["`a >= 11`".into()], 1));
        assert_eq!(
            survivors(-2, 0),
            (vec!["`a >= 9`".into(), "`a >= 8`".into()], 2)
        );
    }

    #[test]
    fn text_report_is_exact() {
        let at = Location {
            file: "src/lib.rs".into(),
            line: 3,
            column: 9,
            code: "a >= b".into(),
            ..Location::default()
        };
        let below = Location {
            file: "src/lib.rs".into(),
            line: 7,
            column: 5,
            code: "s.reset();".into(),
            ..Location::default()
        };
        let report = Report {
            package: "p".into(),
            sites: 2,
            mutants_run: 1,
            suppressed: 2,
            findings: vec![
                Finding::InputGap {
                    at: at.clone(),
                    survivors: vec!["`a > b`".into()],
                    survivor_count: 4,
                    add_tests: vec!["`a` equal to `b` (the original gives true)".into()],
                    observed: Some("nearest values the tests passed: `a` - `b` = -1, 4".into()),
                    tests: vec![],
                    verified: false,
                    likely_equivalent: None,
                },
                Finding::InputGap {
                    at: at.clone(),
                    survivors: vec!["`true`".into()],
                    survivor_count: 1,
                    add_tests: vec![],
                    observed: None,
                    tests: vec![],
                    verified: true,
                    likely_equivalent: None,
                },
                Finding::AssertionGap {
                    at: Location { column: 4, ..at },
                    survivors: vec!["`!(a >= b)`".into()],
                    tests: vec!["t".into()],
                    effects: vec![],
                    effects_of: None,
                    effects_missing: None,
                    witness: None,
                    likely_equivalent: None,
                },
                Finding::AssertionGap {
                    at: below,
                    survivors: vec!["delete `s.reset();`".into()],
                    tests: vec!["t".into()],
                    effects: vec![
                        "with the mutant, `t` no longer runs `s.count = 0;` (src/lib.rs:12)".into(),
                    ],
                    effects_of: None,
                    effects_missing: None,
                    witness: None,
                    likely_equivalent: None,
                },
            ],
            ..Report::default()
        };
        // Findings on one line form one block; a new line starts a new block.
        assert_eq!(
            render_text(&report, false),
            "INPUT GAP  src/lib.rs:3:9\n    a >= b\n\
             \x20 passes every test as: `a > b` (+3 more)  [from the trace, not re-run]\n\
             \x20 nearest values the tests passed: `a` - `b` = -1, 4\n\
             \x20 add a test with `a` equal to `b` (the original gives true)\n\
             \x20 + INPUT GAP  column 9\n    a >= b\n\
             \x20 passes every test as: `true`  [re-run: tests pass]\n\
             \x20 + ASSERTION GAP  column 4\n    a >= b\n\
             \x20 passes every test as: `!(a >= b)`\n\
             \x20 these tests run the changed code and still pass: t\n\
             \x20 add an assertion on what this code is responsible for\n\
             \n\
             ASSERTION GAP  src/lib.rs:7:5\n    s.reset();\n\
             \x20 passes every test as: delete `s.reset();`\n\
             \x20 these tests run the changed code and still pass: t\n\
             \x20 with the mutant, `t` no longer runs `s.count = 0;` (src/lib.rs:12)\n\
             \n\
             p: 2 sites, 2 input gaps, 2 assertion gaps, 1 mutants run (0 killed), 0 sites unreached, 2 findings suppressed\n"
        );
        assert_eq!(
            render_text(
                &Report {
                    package: "q".into(),
                    ..Report::default()
                },
                false
            ),
            "q: 0 sites, 0 input gaps, 0 assertion gaps, 0 mutants run (0 killed), 0 sites unreached\n"
        );

        let mut in_repository = report.clone();
        in_repository.analysis.package_path = "crates/p/".into();
        in_repository.analysis.since = Some("abc".into());
        if let Finding::AssertionGap { at, .. } = &mut in_repository.findings[3] {
            at.id = "assertion_gap|src/lib.rs|f|s.reset();|0".into();
        }
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&in_repository)).unwrap();
        assert_eq!(
            results_of(&sarif)[3]["partialFingerprints"]["tmtFindingId/v2"],
            "assertion_gap|src/lib.rs|f|s.reset();|0"
        );
        assert_eq!(sarif["runs"][0]["properties"]["analysis"]["since"], "abc");
        assert_eq!(sarif["version"], "2.1.0");
        let results = sarif["runs"][0]["results"].as_array().unwrap();
        assert_eq!(results.len(), 4);
        assert_eq!(results[0]["ruleId"], "input-gap");
        assert_eq!(results[3]["ruleId"], "assertion-gap");
        let location = &results[3]["locations"][0]["physicalLocation"];
        assert_eq!(location["artifactLocation"]["uri"], "crates/p/src/lib.rs");
        assert_eq!(
            (
                &location["region"]["startLine"],
                &location["region"]["startColumn"]
            ),
            (&serde_json::json!(7), &serde_json::json!(5))
        );
        assert!(
            results[3]["message"]["text"]
                .as_str()
                .unwrap()
                .starts_with("`s.reset();`: passes every test as: delete `s.reset();`; ")
        );
        let rules = sarif["runs"][0]["tool"]["driver"]["rules"]
            .as_array()
            .unwrap();
        assert_eq!(rules.len(), 7);
    }

    #[test]
    fn a_mutant_built_on_its_own_is_a_survivor_without_a_cause() {
        let survivor = Finding::Survivor {
            at: Location {
                file: "src/lib.rs".into(),
                line: 2,
                column: 1,
                code: "const fn limit() -> u8".into(),
                ..Location::default()
            },
            survivors: vec!["the body of `limit` replaced by `0`".into()],
            witness: None,
            change_since: None,
            advice: None,
            likely_equivalent: None,
        };
        assert_eq!(survivor.kind(), "survivor");
        assert_eq!(survivor.at().line, 2);
        assert_eq!(survivor.survivors().len(), 1);
        let report = Report {
            package: "p".into(),
            findings: vec![survivor],
            ..Report::default()
        };
        // Neither of the two gaps: it is counted and named as what it is.
        assert_eq!(
            render_text(&report, false),
            "SURVIVOR  src/lib.rs:2:1\n    const fn limit() -> u8\n\
             \x20 passes every test as: the body of `limit` replaced by `0`\n\
             \x20 built on its own, where nothing can be recorded: either no test runs this code, or one does and does not check what it gives\n\
             \n\
             p: 0 sites, 0 input gaps, 0 assertion gaps, 0 mutants run (0 killed), 0 sites unreached, 1 survivors of mutants built on their own\n"
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["findings"][0]["kind"], "survivor");
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&report)).unwrap();
        assert_eq!(results_of(&sarif)[0]["ruleId"], "survivor");
        assert!(report.has_gaps());
    }

    #[test]
    fn non_literal_inputs_in_words() {
        assert_eq!(
            input_for("a", "b", LiteralSide::None, 0),
            "`a` equal to `b` if equality is reachable"
        );
        assert_eq!(input_for("a", "b", LiteralSide::None, 1), "`a` = `b` + 1");
        assert_eq!(input_for("a", "b", LiteralSide::None, -1), "`a` = `b` - 1");
        assert_eq!(
            input_for("18", "age", LiteralSide::Lhs(18), -1),
            "`age` = 19"
        );
    }

    #[test]
    fn text_report_sections() {
        let at = Location {
            file: "src/lib.rs".into(),
            line: 3,
            column: 9,
            code: "s.check()?;".into(),
            ..Location::default()
        };
        let report = Report {
            schema_version: SCHEMA_VERSION,
            capabilities: Capabilities::default(),
            mutants: None,
            package: "p".into(),
            analysis: Analysis::default(),
            audit: None,
            evaluation: None,
            gate: None,
            interrupted: false,
            sites: 4,
            skipped_sites: 1,
            skipped: vec![],
            unviable_mutants: 2,
            unviable_edits: vec![],
            mutants_not_built: 0,
            mutants_not_evaluated: 0,
            mutants_not_compiled: 0,
            failed_builds: 0,
            external_sigkills: 0,
            mutants_run: 3,
            mutants_killed: 2,
            mutants_timed_out: 0,
            mutants_survived: 1,
            survivor_breakdown: SurvivorBreakdown {
                reported: 1,
                ..SurvivorBreakdown::default()
            },
            timeout_rechecks: TimeoutRechecks::default(),
            wrapper_grace_outcomes: None,
            suppressed: 0,
            checkpoint_reused: 0,
            baseline: None,
            unassessed_test_changes: vec![],
            unreached_files: vec![],
            findings: vec![Finding::AssertionGap {
                at: at.clone(),
                survivors: vec!["delete `s.check()?;`".into()],
                tests: (0..7).map(|i| format!("tests::t{i}")).collect(),
                effects: vec![],
                effects_of: None,
                effects_missing: None,
                witness: None,
                likely_equivalent: None,
            }],
            unreached: vec![at.clone()],
            unstable: vec![at],
            weakened: vec![],
            weakened_checks: None,
            timings: None,
        };
        let text = render_text(&report, false);
        assert!(
            text.contains("ASSERTION GAP  src/lib.rs:3:9\n    s.check()?;"),
            "{text}"
        );
        assert!(text.contains("tests::t4 (+2 more)"), "{text}");
        assert!(text.contains("UNSTABLE  src/lib.rs:3:9"), "{text}");
        assert!(!text.contains("UNREACHED"), "{text}");
        assert!(
            text.contains("3 mutants run (2 killed), 1 sites unreached, 1 sites skipped"),
            "{text}"
        );
        assert!(
            text.contains(", 2 mutants left out (they do not compile)\n"),
            "{text}"
        );
        assert!(text.contains("--show-unreached"), "{text}");
        let listed = render_text(&report, true);
        assert!(listed.contains("UNREACHED  src/lib.rs:3:9"));
        assert!(!listed.contains("--show-unreached"), "{listed}");
        let one_more = Report {
            findings: vec![Finding::InputGap {
                at: report.unreached[0].clone(),
                survivors: vec!["`a`".into()],
                survivor_count: 2,
                add_tests: vec![],
                observed: None,
                tests: vec![],
                verified: true,
                likely_equivalent: None,
            }],
            ..report.clone()
        };
        assert!(render_text(&one_more, false).contains("`a` (+1 more)"));
        let nothing_unreached = Report {
            unreached: vec![],
            ..report.clone()
        };
        assert!(!render_text(&nothing_unreached, false).contains("--show-unreached"));
        assert!(!Report::default().has_gaps());
    }
    #[test]
    fn unstable_predictions_alone_are_something_to_act_on() {
        let at = Location {
            file: "src/lib.rs".into(),
            line: 1,
            column: 1,
            code: "a > b".into(),
            ..Location::default()
        };
        assert!(!Report::default().has_gaps());
        assert!(
            Report {
                unstable: vec![at],
                ..Report::default()
            }
            .has_gaps()
        );
    }

    #[test]
    fn what_counts_as_a_float_literal() {
        assert_eq!(float_literal("30.5"), Some(30.5));
        assert_eq!(float_literal(" 2.5_f32 "), Some(2.5));
        assert_eq!(float_literal("-1e3"), Some(-1000.0));
        // These parse as floats too, and are not literals: a variable called `inf`, and
        // forms Rust does not accept.
        for text in ["inf", "nan", "-inf", ".5", "+5", "e5", "limit", ""] {
            assert_eq!(float_literal(text), None, "{text}");
        }
        // An integer is a float with a suffix, an exponent or a point alone.
        for text in ["18", "-18", "1_000", "18u32", "0x1f32"] {
            assert_eq!(float_literal(text), None, "{text}");
        }
        assert_eq!(float_literal("1_000_000.5"), Some(1_000_000.5));
        for text in ["18f32", "18_f64", "18.", "18e0", "18E0"] {
            assert_eq!(float_literal(text), Some(18.0), "{text}");
        }
        // Parentheses, and what may stand between a sign and the number.
        for text in [
            "(-0.5)",
            "- 0.5",
            "-(0.5_f64)",
            "((-0.5_f32))",
            "-(-(-5e-1))",
        ] {
            assert_eq!(float_literal(text), Some(-0.5), "{text}");
        }
        for text in [
            "(18)",
            "(-18)",
            "(x)",
            "(0.5 + x)",
            "(0.5, 1.5)",
            "0.5.sin()",
            "(0.5",
        ] {
            assert_eq!(float_literal(text), None, "{text}");
        }
        let single = |text| parse_float_literal(text).unwrap().1;
        assert!(single("(-0.5_f32)") && single("18f32"));
        assert!(!single("(0.5)") && !single("0.5_f64"));
    }

    #[test]
    fn a_float_shift_that_does_not_move_the_literal_is_dropped() {
        // At 2^53 the next float below is 1 away and the next above 2 away.
        let survivors_of = |source: &str| {
            let site = site_of(source);
            let mut obs = Obs::of_f(-4.0);
            obs.merge(&Obs::of_f(4.0));
            let gap = InputGap::EqualNeverObserved {
                flipped: CmpOp::Ge,
                float_gap: obs.float_gap(),
                never_equal: false,
                flip_left_out: false,
            };
            match input_gap_finding("f.rs", &site, &gap, &obs, true) {
                Some(Finding::InputGap {
                    survivors,
                    survivor_count,
                    ..
                }) => (survivors, survivor_count),
                _ => panic!(),
            }
        };
        // Shifts of +2 and -2 are proposed. Both move the literal.
        assert_eq!(
            survivors_of("fn f(x: f64) -> bool { x > 9007199254740992.0 }"),
            (
                vec![
                    "`x >= 9007199254740992.0`".to_string(),
                    "`x > 9007199254740994.0`".to_string(),
                    "`x > 9007199254740990.0`".to_string(),
                ],
                3
            )
        );
        // At 2^54 only the step down is a different number, and on the left of the
        // comparison the literal moves the other way.
        assert_eq!(
            survivors_of("fn f(x: f64) -> bool { x > 18014398509481984.0 }"),
            (
                vec![
                    "`x >= 18014398509481984.0`".to_string(),
                    "`x > 1.8014398509481982e16`".to_string(),
                ],
                2
            )
        );
        assert_eq!(
            survivors_of("fn f(x: f64) -> bool { 18014398509481984.0 > x }"),
            (
                vec![
                    "`18014398509481984.0 >= x`".to_string(),
                    "`1.8014398509481982e16 > x`".to_string(),
                ],
                2
            )
        );
        // With the literal on the left, the nearest values are those of the other side.
        let site = site_of("fn f(x: f64) -> bool { 1.5 > x }");
        let mut obs = Obs::of_f(-1.0);
        obs.merge(&Obs::of_f(2.0));
        let gap = InputGap::EqualNeverObserved {
            flipped: CmpOp::Ge,
            float_gap: obs.float_gap(),
            never_equal: false,
            flip_left_out: false,
        };
        let Some(Finding::InputGap { observed, .. }) =
            input_gap_finding("f.rs", &site, &gap, &obs, true)
        else {
            panic!()
        };
        assert_eq!(
            observed.as_deref(),
            Some(
                "nearest values the tests passed: `x` = -0.5, 2.5; any threshold between them passes"
            )
        );
        // Far above, neither does.
        assert_eq!(
            survivors_of("fn f(x: f64) -> bool { x > 1e30 }"),
            (vec!["`x >= 1e30`".to_string()], 1)
        );
    }

    #[test]
    fn the_effects_are_said_of_the_mutant_they_were_seen_with() {
        let gap = |survivors: &[&str], effects_of: Option<&str>| Finding::AssertionGap {
            at: Location {
                file: "src/lib.rs".into(),
                line: 1,
                column: 1,
                code: "a < b".into(),
                ..Location::default()
            },
            survivors: survivors.iter().map(|s| s.to_string()).collect(),
            tests: vec!["tests::t".into()],
            effects: vec!["with the mutant, `tests::t` now runs `x;` (src/lib.rs:2)".into()],
            effects_of: effects_of.map(str::to_string),
            effects_missing: None,
            witness: None,
            likely_equivalent: None,
        };
        // Of several mutants one was followed: the report says which.
        let body = finding_body(&gap(&["`a <= b`", "`a == b`"], Some("`a <= b`")), false);
        assert_eq!(
            body[2..],
            [
                "followed one of them through the tests: `a <= b`",
                "with the mutant, `tests::t` now runs `x;` (src/lib.rs:2)"
            ]
        );
        // A single mutant needs no saying, and nothing is said where nothing is known.
        for single in [
            gap(&["`a <= b`"], Some("`a <= b`")),
            gap(&["`a <= b`", "`a == b`"], None),
        ] {
            let body = finding_body(&single, false);
            assert_eq!(body.len(), 3, "{body:?}");
            assert!(body[2].starts_with("with the mutant"), "{body:?}");
        }
    }

    #[test]
    fn an_audit_is_said_in_the_summary() {
        let mut report = Report {
            package: "p".into(),
            audit: Some(Audit {
                sampled: 2,
                survivors: 7,
                ..Audit::default()
            }),
            ..Report::default()
        };
        let text = render_text(&report, false);
        assert!(
            text.ends_with(
                "\naudit: 2 of 7 surviving mutants run against all tests, 0 failed one they had not been run against\n\
                 audit: recorded once more, the tests did the same\n"
            ),
            "{text}"
        );
        let audit = report.audit.as_mut().unwrap();
        audit.disagreements.push(Location {
            file: "src/lib.rs".into(),
            line: 3,
            column: 5,
            code: "x > 5".into(),
            ..Location::default()
        });
        audit.trace_differences.push(TraceDifference {
            binary: "p".into(),
            records: 4,
            rerun_failed: false,
        });
        let text = render_text(&report, false);
        assert!(
            text.ends_with(
                "all tests, 1 failed one they had not been run against\n\
                 \x20 src/lib.rs:3:5  x > 5\n\
                 audit: recorded once more, `p` differs in 4 records: its tests do not always do the same\n"
            ),
            "{text}"
        );
        // Mutants built from the source are said only where some were, with what differs.
        assert!(!text.contains("built from the source"), "{text}");
        let audit = report.audit.as_mut().unwrap();
        audit.rebuilt = 1;
        audit.not_compared = 1;
        let text = render_text(&report, false);
        assert!(
            text.contains(
                "\naudit: 1 mutants chosen to be built from the source as well: 0 compared, 0 with another result than as a probe, 1 that could not be compared\n"
            ),
            "{text}"
        );
        let audit = report.audit.as_mut().unwrap();
        audit.rebuilt = 5;
        audit.compared = 4;
        audit.source_disagreements.push(SourceDisagreement {
            at: Location {
                file: "src/lib.rs".into(),
                line: 9,
                column: 14,
                code: "note(asked)".into(),
                ..Location::default()
            },
            mutant: "the guard `note(asked)` replaced by `true`".into(),
            as_probe: "passes".into(),
            built: "fails".into(),
        });
        let text = render_text(&report, false);
        assert!(
            text.contains(
                "\naudit: 5 mutants chosen to be built from the source as well: 4 compared, 1 with another result than as a probe, 1 that could not be compared\n\
                 \x20 src/lib.rs:9:14  the guard `note(asked)` replaced by `true`: passes as a probe, fails built\n"
            ),
            "{text}"
        );
        assert!(!render_text(&Report::default(), false).contains("audit"));
    }

    #[test]
    fn lists_and_counts_at_their_limits() {
        let items: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        assert_eq!(list(&items, 3), "a, b, c");
        assert_eq!(list(&items, 2), "a, b (+1 more)");
        assert_eq!(list(&items, 1), "a (+2 more)");
        let one = Report {
            package: "p".into(),
            suppressed: 1,
            unviable_mutants: 1,
            ..Report::default()
        };
        assert!(
            render_text(&one, false).contains(", 1 mutants left out (they do not compile)"),
            "{}",
            render_text(&one, false)
        );
        assert!(!render_text(&Report::default(), false).contains("left out"));
        assert!(!render_text(&one, false).contains("--rebuild"));
        assert!(!render_text(&one, false).contains("not evaluated"));
        let at_top = Report {
            mutants_not_evaluated: 1,
            ..Report::default()
        };
        assert!(
            render_text(&at_top, false).ends_with(
                "\n(1 mutants not evaluated: a range that ends at the largest value of its type cannot be made to include it, or a run that could not be judged)\n"
            ),
            "{}",
            render_text(&at_top, false)
        );
        // Each reason is said for the mutants it holds for, and only when it holds for some.
        let not_built = Report {
            mutants_not_evaluated: 5,
            mutants_not_compiled: 5,
            ..Report::default()
        };
        let text = render_text(&not_built, false);
        assert!(
            text.ends_with("\n(5 mutants not evaluated: their code is not part of this build (a `cfg` or a feature that is off, or a file of another target); other --features may build it)\n"),
            "{text}"
        );
        assert!(!text.contains("largest value"), "{text}");
        let both = Report {
            mutants_not_evaluated: 7,
            mutants_not_compiled: 5,
            ..Report::default()
        };
        let text = render_text(&both, false);
        assert!(
            text.contains("(5 mutants not evaluated: their code"),
            "{text}"
        );
        assert!(
            text.contains("\n(2 mutants not evaluated: a range"),
            "{text}"
        );
        let quick = Report {
            mutants_not_built: 1,
            ..Report::default()
        };
        assert!(
            render_text(&quick, false)
                .ends_with("\n(1 more mutants need a build of their own: --rebuild runs them)\n"),
            "{}",
            render_text(&quick, false)
        );
        let slow = Report {
            mutants_run: 5,
            mutants_killed: 4,
            mutants_timed_out: 2,
            ..Report::default()
        };
        assert!(
            render_text(&slow, false)
                .contains("5 mutants run (4 killed, 2 of them by the time limit), 0 sites"),
            "{}",
            render_text(&slow, false)
        );
        assert!(!render_text(&one, false).contains("time limit"));
        let once = Report {
            mutants_timed_out: 1,
            ..slow.clone()
        };
        assert!(
            render_text(&once, false).contains("(4 killed, 1 of them by the time limit)"),
            "{}",
            render_text(&once, false)
        );
        assert!(
            render_text(&one, false).contains(", 1 findings suppressed"),
            "{}",
            render_text(&one, false)
        );
        assert!(!render_text(&Report::default(), false).contains("suppressed"));
    }

    #[test]
    fn findings_are_put_in_reading_order() {
        let gap = |file: &str, line: usize, column: usize, survivor: &str| Finding::AssertionGap {
            at: Location {
                file: file.into(),
                line,
                column,
                code: "x".into(),
                ..Location::default()
            },
            survivors: vec![survivor.into()],
            tests: vec![],
            effects: vec![],
            effects_of: None,
            effects_missing: None,
            witness: None,
            likely_equivalent: None,
        };
        let mut report = Report {
            findings: vec![
                gap("src/b.rs", 1, 1, "b"),
                gap("src/a.rs", 9, 5, "statement"),
                gap("src/a.rs", 7, 2, "above it"),
                gap("src/a.rs", 9, 5, "its operator"),
                gap("src/a.rs", 9, 3, "left of both"),
            ],
            ..Report::default()
        };
        report.sort_findings();
        let order: Vec<&str> = report
            .findings
            .iter()
            .map(|f| match f {
                Finding::AssertionGap { survivors, .. } => survivors[0].as_str(),
                _ => panic!(),
            })
            .collect();
        // Findings at one position keep the order they were made in.
        assert_eq!(
            order,
            ["above it", "left of both", "statement", "its operator", "b"]
        );
    }
    #[test]
    fn second_replacements_guards_fields_and_bodies_in_words() {
        let all = |src: &str| discover(src, 0).unwrap().sites;
        let add = site_of("fn f(total: u32, fee: u32) -> u32 { total + fee }");
        assert_eq!(describe(&add, Mutation::ArithSwap2), "`total * fee`");
        let Some(Finding::InputGap {
            survivors,
            add_tests,
            ..
        }) = arith_gap_finding("f.rs", &add, Mutation::ArithSwap2, true)
        else {
            panic!()
        };
        assert_eq!(survivors, ["`total * fee`"]);
        assert_eq!(
            add_tests,
            ["operands for which `total + fee` and `total * fee` differ"]
        );
        let sites = all("fn f(bits: &mut u8, mask: u8) { *bits ^= mask; *bits <<= 1 }");
        let arith: Vec<&Site> = sites
            .iter()
            .filter(|s| matches!(s.kind, SiteKind::Arith { .. }))
            .collect();
        assert_eq!(describe(arith[0], Mutation::ArithSwap), "`*bits &= mask`");
        assert_eq!(describe(arith[0], Mutation::ArithSwap2), "`*bits |= mask`");
        let collect = site_of("fn f(bits: &mut u8, mask: u8) { *bits |= mask }");
        assert_eq!(
            arith_gap_finding("f.rs", &collect, Mutation::ArithSwap2, true),
            None
        );
        // A shift has one replacement: no second finding.
        assert_eq!(
            arith_gap_finding("f.rs", arith[1], Mutation::ArithSwap2, true),
            None
        );

        let sites = all("fn f(k: Option<i32>, base: O) -> O { \
             let d = match k { Some(n) if n > 1 => -n, _ => 0 }; O { depth: d, ..base } }");
        let of = |pick: &dyn Fn(&SiteKind) -> bool| sites.iter().find(|s| pick(&s.kind)).unwrap();
        let guard = of(&|k| matches!(k, SiteKind::Guard { .. }));
        assert_eq!(
            describe(guard, Mutation::Const(true)),
            "the guard `n > 1` replaced by `true`"
        );
        assert_eq!(
            guard_gap_finding("f.rs", guard, false, true),
            Finding::InputGap {
                at: location("f.rs", guard),
                survivors: vec!["the guard `n > 1` replaced by `false`".into()],
                survivor_count: 1,
                add_tests: vec!["a case where the guard `n > 1` is true".into()],
                observed: None,
                tests: vec![],
                verified: true,
                likely_equivalent: None,
            }
        );
        let neg = of(&|k| matches!(k, SiteKind::Neg { .. }));
        assert_eq!(describe(neg, Mutation::Delete), "`n`");
        let field = of(&|k| matches!(k, SiteKind::Field { .. }));
        assert_eq!(
            describe(field, Mutation::Delete),
            "without the field `depth: d` (it is then `(base).depth`)"
        );
        let body = of(&|k| matches!(k, SiteKind::Body { .. }));
        assert_eq!(
            describe(body, Mutation::Delete),
            "the body of `f` replaced by `Default::default()`"
        );
        assert_eq!(
            location("f.rs", body).code,
            "fn f(k: Option<i32>, base: O) -> O"
        );
    }

    #[test]
    fn audit_reports_unjudged_all_tests_reruns_in_text_and_json() {
        let mut report = Report {
            package: "demo".into(),
            audit: Some(Audit {
                sampled: 3,
                survivors: 3,
                not_audited: 2,
                ..Audit::default()
            }),
            ..Report::default()
        };
        let text = render_text(&report, false);
        assert!(
            text.contains(
                "audit: 3 of 3 surviving mutants run against all tests, 0 failed one they had not been run against, 2 could not be judged\n"
            ),
            "{text}"
        );
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["audit"]["not_audited"], 2);

        report.audit.as_mut().unwrap().not_audited = 0;
        let clean_text = render_text(&report, false);
        assert!(!clean_text.contains("could not be judged"), "{clean_text}");
        let clean_value = serde_json::to_value(&report).unwrap();
        assert!(clean_value["audit"].get("not_audited").is_none());
    }

    #[test]
    fn sarif_emits_unstable_predictions() {
        let report = Report {
            package: "demo".into(),
            unstable: vec![Location {
                file: "src/lib.rs".into(),
                line: 12,
                column: 5,
                code: "age >= 18".into(),
                ..Location::default()
            }],
            ..Report::default()
        };
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&report)).unwrap();
        let results = sarif["runs"][0]["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["ruleId"], "unstable-prediction");
        assert_eq!(results[0]["level"], "error");
        assert_eq!(
            results[0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
            "src/lib.rs"
        );
    }

    #[test]
    fn markdown_lists_the_audit_disagreements_and_unreported_survivors_text_does() {
        let at = |line: usize, code: &str| Location {
            file: "src/lib.rs".into(),
            line,
            column: 9,
            code: code.into(),
            ..Location::default()
        };
        let report = Report {
            package: "demo".into(),
            mutants_run: 9,
            mutants_killed: 4,
            mutants_survived: 5,
            survivor_breakdown: SurvivorBreakdown {
                redundant_constant: 2,
                preexisting_unchanged: 1,
                unchanged_not_compared: 1,
                unconfirmed_gap: 1,
                ..SurvivorBreakdown::default()
            },
            suppressed: 1,
            baseline: Some(PathBuf::from("tmt-baseline.json")),
            audit: Some(Audit {
                survivors: 4,
                sampled: 2,
                disagreements: vec![at(12, "x > 0")],
                rebuilt: 1,
                compared: 1,
                source_disagreements: vec![SourceDisagreement {
                    at: at(30, "a + b"),
                    mutant: "`a - b`".into(),
                    as_probe: "passes".into(),
                    built: "fails".into(),
                }],
                ..Audit::default()
            }),
            ..Report::default()
        };
        let text = render_text(&report, false);
        let unreported = "5 surviving mutants not reported as findings: 2 redundant constant, 1 preexisting in unchanged code, 1 in unchanged code (earlier tests could not be evaluated), 1 from unconfirmed gaps";
        assert!(text.contains(&format!("({unreported})\n")), "{text}");
        assert!(text.contains("  src/lib.rs:12:9  x > 0\n"), "{text}");
        assert!(
            text.contains("  src/lib.rs:30:9  `a - b`: passes as a probe, fails built\n"),
            "{text}"
        );
        for md in [
            render_markdown(&report, false),
            render_markdown_summary(&report, false),
        ] {
            assert!(md.contains(&format!("- {unreported}\n")), "{md}");
            assert!(md.contains("  - `src/lib.rs:12:9` — `x > 0`\n"), "{md}");
            assert!(
                md.contains("  - `src/lib.rs:30:9` — `a - b`: passes as a probe, fails built\n"),
                "{md}"
            );
            assert!(
                md.contains("- **Suppressed**: 1 (baseline `tmt-baseline.json`)\n"),
                "{md}"
            );
        }
    }

    #[test]
    fn skip_reasons_are_spelled_as_in_json_everywhere() {
        for reason in SkipReason::ALL {
            // A new reason must be added to `ALL`: this match does not compile without it.
            match reason {
                SkipReason::ProbeCompileError
                | SkipReason::ProbeReplacedBySourceRebuild
                | SkipReason::RequiresSourceRebuild
                | SkipReason::SourceNotBuilt
                | SkipReason::UnparseableSource
                | SkipReason::ChangeNotEvaluated => {}
            }
            assert_eq!(
                serde_json::to_value(reason).unwrap(),
                serde_json::json!(reason.as_str())
            );
        }
        let report = Report {
            mutants: Some(vec![]),
            skipped: vec![SkippedSite::new(
                Location {
                    file: "src/lib.rs".into(),
                    line: 2,
                    column: 5,
                    code: "a < b".into(),
                    ..Location::default()
                },
                (2, 10),
                SkipReason::RequiresSourceRebuild,
                None,
            )],
            ..Report::default()
        };
        let md = render_markdown(&report, false);
        assert!(
            md.contains("- `src/lib.rs:2:5` — `requires_source_rebuild`\n"),
            "{md}"
        );
    }

    #[test]
    fn sarif_fingerprints_tell_apart_the_variants_at_one_site() {
        let at = Location {
            file: "src/lib.rs".into(),
            line: 3,
            column: 5,
            code: "x.clamp(lo, hi)".into(),
            item: "f".into(),
            id: "input_gap|src/lib.rs|f|x.clamp(lo, hi)|0".into(),
            ..Default::default()
        };
        let gap = |survivor: &str| Finding::InputGap {
            at: at.clone(),
            survivors: vec![survivor.into()],
            survivor_count: 1,
            add_tests: vec![],
            observed: None,
            tests: vec![],
            verified: false,
            likely_equivalent: None,
        };
        let report = Report {
            findings: vec![
                gap("`x.max(lo)`"),
                gap("`x.min(hi)`"),
                // The same words twice still make two results.
                gap("`x.min(hi)`"),
            ],
            ..Report::default()
        };
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&report)).unwrap();
        let results = sarif["runs"][0]["results"].as_array().unwrap();
        // The id baselines use is kept as it was.
        for result in results {
            assert_eq!(
                result["partialFingerprints"]["tmtFindingId/v2"],
                at.id.as_str()
            );
        }
        let v3: Vec<&str> = results
            .iter()
            .map(|r| {
                r["partialFingerprints"]["tmtFindingId/v3"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(
            v3,
            [
                "input_gap|src/lib.rs|f|x.clamp(lo, hi)|0|[\"`x.max(lo)`\"]",
                "input_gap|src/lib.rs|f|x.clamp(lo, hi)|0|[\"`x.min(hi)`\"]",
                "input_gap|src/lib.rs|f|x.clamp(lo, hi)|0|[\"`x.min(hi)`\"]#1",
            ]
        );
        // The same report gives the same fingerprints.
        assert_eq!(render_sarif(&report), render_sarif(&report));
    }

    #[test]
    fn sarif_weakened_test_results_carry_the_fingerprints_of_the_findings_they_name() {
        let at = Location {
            file: "src/lib.rs".into(),
            line: 3,
            column: 5,
            code: "x.clamp(lo, hi)".into(),
            item: "f".into(),
            id: "input_gap|src/lib.rs|f|x.clamp(lo, hi)|0".into(),
            ..Default::default()
        };
        let gap = |survivor: &str| Finding::InputGap {
            at: at.clone(),
            survivors: vec![survivor.into()],
            survivor_count: 1,
            add_tests: vec![],
            observed: None,
            tests: vec![],
            verified: false,
            likely_equivalent: None,
        };
        // Both bounds of one `clamp` in unchanged code survive after the tests changed.
        let report = Report {
            findings: vec![gap("`x.max(lo)`"), gap("`x.min(hi)`")],
            weakened: vec![at.clone(), at.clone()],
            ..Report::default()
        };
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&report)).unwrap();
        let results = sarif["runs"][0]["results"].as_array().unwrap();
        let v3_of = |rule: &str| -> Vec<String> {
            results
                .iter()
                .filter(|r| r["ruleId"] == rule)
                .map(|r| {
                    assert_eq!(
                        r["partialFingerprints"]["tmtFindingId/v2"],
                        at.id.as_str(),
                        "{r:#}"
                    );
                    r["partialFingerprints"]["tmtFindingId/v3"]
                        .as_str()
                        .unwrap_or_else(|| panic!("no v3 fingerprint: {r:#}"))
                        .to_string()
                })
                .collect()
        };
        let gaps = v3_of("input-gap");
        // Each weakened-test result is told apart from the other, by the variant it names.
        assert_eq!(v3_of("weakened-test"), gaps);
        assert_ne!(gaps[0], gaps[1]);

        // A weakened location no finding has (a report not made by the driver) still
        // gets a fingerprint of its own.
        let report = Report {
            findings: vec![],
            weakened: vec![at.clone(), at.clone()],
            ..Report::default()
        };
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&report)).unwrap();
        let v3: Vec<&str> = sarif["runs"][0]["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                r["partialFingerprints"]["tmtFindingId/v3"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(v3, [at.id.clone(), format!("{}#1", at.id)]);
    }

    #[test]
    fn counts_reconcile_requires_one_weakened_entry_per_reported_weakened_finding() {
        let at = Location {
            file: "src/lib.rs".into(),
            line: 4,
            column: 8,
            code: "age >= 18".into(),
            id: "input_gap|src/lib.rs|f|age >= 18|0".into(),
            ..Location::default()
        };
        let finding = Finding::Survivor {
            at: at.clone(),
            survivors: vec!["`age > 18`".into()],
            witness: None,
            change_since: None,
            advice: None,
            likely_equivalent: None,
        };
        let base = Report {
            sites: 1,
            mutants_run: 2,
            mutants_killed: 0,
            mutants_survived: 2,
            suppressed: 1,
            survivor_breakdown: SurvivorBreakdown {
                reported: 1,
                suppressed: 1,
                ..SurvivorBreakdown::default()
            },
            findings: vec![finding],
            weakened: vec![at.clone()],
            weakened_checks: Some(WeakenedChecks {
                sites: 1,
                evaluated: 2,
                weakened: 1,
                suppressed: 1,
                ..WeakenedChecks::default()
            }),
            ..Report::default()
        };
        assert!(base.counts_reconcile());
        // A suppressed weakened finding left in `weakened` (what SARIF and JSON print).
        let mut stale = base.clone();
        stale.weakened.push(Location {
            line: 9,
            code: "x < 3".into(),
            id: "input_gap|src/lib.rs|f|x < 3|0".into(),
            ..at.clone()
        });
        assert!(!stale.counts_reconcile());
        // The entry of a weakened finding that is gone, even with the counts right.
        let mut gone = base.clone();
        gone.weakened[0].line = 9;
        assert!(!gone.counts_reconcile());
        let mut missing = base;
        missing.weakened.clear();
        assert!(!missing.counts_reconcile());
    }

    #[test]
    fn sarif_emits_weakened_and_audit_disagreements_and_has_gaps() {
        let loc = Location {
            file: "src/lib.rs".into(),
            line: 20,
            column: 9,
            code: "x > 0".into(),
            ..Location::default()
        };
        let report = Report {
            package: "demo".into(),
            weakened: vec![loc.clone()],
            audit: Some(Audit {
                survivors: 1,
                sampled: 1,
                disagreements: vec![loc.clone()],
                not_audited: 0,
                rebuilt: 1,
                compared: 1,
                not_compared: 0,
                source_disagreements: vec![SourceDisagreement {
                    at: loc,
                    mutant: "`x >= 0`".into(),
                    as_probe: "passes".into(),
                    built: "fails".into(),
                }],
                trace_rerun_incomplete: false,
                trace_differences: vec![
                    TraceDifference {
                        binary: "unit".into(),
                        records: 3,
                        rerun_failed: false,
                    },
                    TraceDifference {
                        binary: "flaky".into(),
                        records: 0,
                        rerun_failed: true,
                    },
                    TraceDifference {
                        binary: "flaky-diff".into(),
                        records: 2,
                        rerun_failed: true,
                    },
                ],
            }),
            ..Report::default()
        };
        assert!(report.has_gaps());
        let text = render_text(&report, false);
        assert!(
            text.contains("`flaky` did not pass: its tests do not always do the same"),
            "{text}"
        );
        assert!(
            text.contains(
                "`flaky-diff` did not pass and differs in 2 records: its tests do not always do the same"
            ),
            "{text}"
        );
        let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&report)).unwrap();
        let results = sarif["runs"][0]["results"].as_array().unwrap();
        let rules: Vec<_> = results
            .iter()
            .map(|r| (r["ruleId"].as_str().unwrap(), r["level"].as_str().unwrap()))
            .collect();
        assert_eq!(
            rules,
            [
                ("weakened-test", "warning"),
                ("audit-disagreement", "error"),
                ("audit-disagreement", "error"),
                ("audit-disagreement", "error"),
                ("audit-disagreement", "error"),
                ("audit-disagreement", "error"),
            ]
        );
        assert!(
            results[4]["message"]["text"]
                .as_str()
                .unwrap()
                .contains("did not pass"),
            "{}",
            results[4]
        );
        assert!(
            results[5]["message"]["text"]
                .as_str()
                .unwrap()
                .contains("did not pass and differed in 2 records"),
            "{}",
            results[5]
        );
        assert!(sarif["runs"][0]["properties"].get("audit").is_some());
    }

    #[test]
    fn render_text_sanitizes_terminal_escape_sequences_bidi_and_injected_newlines() {
        let report = Report {
            package: "pkg\x1b[31mred\x1b[0m\nFAKE".into(),
            sites: 1,
            findings: vec![Finding::AssertionGap {
                at: Location {
                    file: "src/\x1b]52;c;evil\x07lib.rs".into(),
                    line: 10,
                    column: 5,
                    code: "x\u{202e} == 1\r\nFAKE LINE".into(),
                    ..Location::default()
                },
                survivors: vec!["`x \x1b[2J!= 1`".into()],
                tests: vec!["tests::\u{009b}31mspoof".into()],
                effects: vec![],
                effects_of: None,
                effects_missing: None,
                witness: None,
                likely_equivalent: None,
            }],
            ..Report::default()
        };
        assert_eq!(report.schema_version, SCHEMA_VERSION);
        let json: serde_json::Value = serde_json::to_value(&report).unwrap();
        assert_eq!(json["schema_version"], SCHEMA_VERSION);
        // JSON remains lossless.
        assert!(json["package"].as_str().unwrap().contains('\x1b'));

        let text = render_text(&report, false);
        assert!(!text.contains('\x1b'), "{text:?}");
        assert!(!text.contains('\x07'), "{text:?}");
        assert!(!text.contains('\u{009b}'), "{text:?}");
        assert!(!text.contains('\u{202e}'), "{text:?}");
        assert!(!text.contains('\r'), "{text:?}");
        // Injected newlines in untrusted fields cannot start a forged line.
        assert!(!text.lines().any(|l| l.starts_with("FAKE")), "{text:?}");
        assert!(text.contains("src/lib.rs:10:5"), "{text:?}");
        assert!(text.contains("pkgred FAKE:"), "{text:?}");

        // C1 OSC/DCS, C1 ST terminator, nF ESC ( B, and incomplete OSC do not leak payloads
        // or swallow subsequent fields on the same line.
        assert_eq!(sanitize_inline("a\u{009d}0;title\u{009c}b"), "ab");
        assert_eq!(sanitize_inline("a\u{0090}dcs-payload\u{009c}b"), "ab");
        assert_eq!(sanitize_inline("a\x1b]0;title\u{009c}b"), "ab");
        assert_eq!(sanitize_inline("a\x1b(Bb"), "ab");
        let report_unclosed = Report {
            package: "p".into(),
            sites: 1,
            findings: vec![Finding::AssertionGap {
                at: Location {
                    file: "src/lib.rs".into(),
                    line: 1,
                    column: 1,
                    code: "x == 1".into(),
                    ..Location::default()
                },
                survivors: vec!["`a\x1b]0;unterminated".into(), "`b`".into()],
                tests: vec!["t".into()],
                effects: vec![],
                effects_of: None,
                effects_missing: None,
                witness: None,
                likely_equivalent: None,
            }],
            ..Report::default()
        };
        let unclosed_text = render_text(&report_unclosed, false);
        assert!(unclosed_text.contains("`a, `b`"), "{unclosed_text:?}");
    }

    #[test]
    fn bitor_bitxor_input_gap_advice_mentions_shared_bits_and_disjoint_equivalence() {
        let found = crate::instrument::discover("fn f(a: u8, b: u8) -> u8 { a | b }", 0).unwrap();
        let site = found
            .sites
            .iter()
            .find(|s| matches!(s.kind, SiteKind::Arith { .. }))
            .expect("arith site");
        let Some(Finding::InputGap { add_tests, .. }) =
            arith_gap_finding("src/lib.rs", site, Mutation::ArithSwap2, true)
        else {
            panic!("expected InputGap for | -> ^");
        };
        assert_eq!(add_tests.len(), 1);
        assert!(
            add_tests[0].contains("share at least one set bit")
                && add_tests[0].contains("disjoint by construction"),
            "{add_tests:?}"
        );
    }

    #[test]
    fn byte_and_char_literal_nearest_values_match_pict_table() {
        let table = include_str!("../tests/data/literal-nearest.pict.tsv");
        let mut rows = 0;
        for line in table.lines().skip(1).filter(|l| !l.trim().is_empty()) {
            let cols: Vec<&str> = line.split('\t').collect();
            assert_eq!(cols.len(), 4, "unexpected row: {line}");
            let (lit_kind, lit_side, cmp_op, obs_kind) = (cols[0], cols[1], cols[2], cols[3]);
            let (lit_text, lit_val): (&str, Option<i128>) = match lit_kind {
                "byte_ascii" => ("b'A'", Some(65)),
                "byte_escape" => ("b'\\n'", Some(10)),
                "byte_non_ascii" => ("b'\\xfe'", Some(254)),
                "char_ascii" => ("'A'", Some(65)),
                "char_unicode" => ("'あ'", Some('あ' as u32 as i128)),
                "int" => ("65", Some(65)),
                "none" => ("other", None),
                other => panic!("unexpected LitKind: {other}"),
            };
            let (lhs, rhs, literal) = match (lit_val, lit_side) {
                (Some(k), "rhs") => ("tag", lit_text, LiteralSide::Rhs(k)),
                (Some(k), "lhs") => (lit_text, "tag", LiteralSide::Lhs(k)),
                (None, _) => ("tag", "other", LiteralSide::None),
                other => panic!("unexpected LitSide: {other:?}"),
            };
            let obs = match obs_kind {
                "pos_only" => Obs::of_d(46),
                "neg_only" => Obs::of_d(-1),
                "both_sides" => {
                    let mut o = Obs::of_d(-2);
                    o.merge(&Obs::of_d(1));
                    o
                }
                "eq_only" => Obs::of_d(0),
                other => panic!("unexpected ObsKind: {other}"),
            };
            let observed = observed_values(lhs, rhs, literal, &obs).expect("valued obs");
            match lit_kind {
                "byte_ascii" => {
                    if lit_side == "rhs" && obs_kind == "pos_only" {
                        assert_eq!(
                            observed,
                            "nearest values the tests passed: `tag` = b'o' (111)"
                        );
                    } else {
                        assert!(
                            observed.contains("b'") && observed.contains('('),
                            "{observed}"
                        );
                    }
                }
                "byte_escape" => {
                    if lit_side == "rhs" && obs_kind == "eq_only" {
                        assert_eq!(
                            observed,
                            "nearest values the tests passed: `tag` = b'\\n' (10)"
                        );
                    } else if lit_side == "lhs" && obs_kind == "pos_only" {
                        // 10 - 46 = -36 < 0: falls back cleanly to plain integer.
                        assert_eq!(observed, "nearest values the tests passed: `tag` = -36");
                    } else {
                        assert!(
                            observed.contains("b'") && observed.contains('('),
                            "{observed}"
                        );
                    }
                }
                "byte_non_ascii" => {
                    if lit_side == "rhs" && obs_kind == "pos_only" {
                        // 254 + 46 = 300 > u8::MAX: falls back cleanly to plain integer.
                        assert_eq!(observed, "nearest values the tests passed: `tag` = 300");
                    } else {
                        assert!(observed.contains("b'\\x"), "{observed}");
                    }
                }
                "char_ascii" => {
                    if lit_side == "rhs" && obs_kind == "pos_only" {
                        assert_eq!(
                            observed,
                            "nearest values the tests passed: `tag` = 'o' (111)"
                        );
                    } else {
                        assert!(
                            observed.contains('\'') && !observed.contains("b'"),
                            "{observed}"
                        );
                    }
                }
                "char_unicode" => {
                    assert!(
                        observed.contains('\'') && !observed.contains("b'"),
                        "{observed}"
                    );
                }
                "int" => {
                    assert!(!observed.contains('\''), "{observed}");
                }
                "none" => {
                    assert!(observed.contains("`tag` - `other` = "), "{observed}");
                }
                _ => unreachable!(),
            }

            // Also check input_for and Shift description for ordering ops on both literal sides.
            if lit_kind == "byte_ascii" {
                let expected_input = "`tag` = b'A' (65)";
                assert_eq!(input_for(lhs, rhs, literal, 0), expected_input);
                if cmp_op != "eq" {
                    let op_sym = if cmp_op == "ge" { ">=" } else { "<" };
                    let expr = if lit_side == "rhs" {
                        format!("tag {op_sym} b'A'")
                    } else {
                        format!("b'A' {op_sym} tag")
                    };
                    let site = site_of(&format!("fn f(tag: u8) -> bool {{ {expr} }}"));
                    let expected = if lit_side == "rhs" {
                        format!("`tag {op_sym} b'B'`")
                    } else {
                        format!("`b'@' {op_sym} tag`")
                    };
                    assert_eq!(describe(&site, Mutation::Shift(1)), expected);
                }
            }
            if lit_kind == "char_ascii" {
                let expected_input = "`tag` = 'A' (65)";
                assert_eq!(input_for(lhs, rhs, literal, 0), expected_input);
                if cmp_op != "eq" {
                    let op_sym = if cmp_op == "ge" { ">=" } else { "<" };
                    let expr = if lit_side == "rhs" {
                        format!("tag {op_sym} 'A'")
                    } else {
                        format!("'A' {op_sym} tag")
                    };
                    let site = site_of(&format!("fn f(tag: char) -> bool {{ {expr} }}"));
                    let expected = if lit_side == "rhs" {
                        format!("`tag {op_sym} 'B'`")
                    } else {
                        format!("`'@' {op_sym} tag`")
                    };
                    assert_eq!(describe(&site, Mutation::Shift(1)), expected);
                }
            }
            rows += 1;
        }
        assert!(rows >= 25, "expected full PICT table, got {rows} rows");

        // Ordinal 0xD800 maps cleanly to '\u{e000}' (57344), skipping surrogates;
        // out-of-range ordinals fall back to plain integers without panicking.
        assert_eq!(
            format_literal_value(0xd800, LiteralDisplay::Char),
            "'\\u{e000}' (57344)"
        );
        assert_eq!(
            format_literal_value(0x10_d800, LiteralDisplay::Char),
            "1103872"
        );
    }

    #[test]
    fn one_line_preserves_literal_whitespace_and_handles_lifetimes() {
        // Outside literals: collapse whitespace runs.
        assert_eq!(one_line("  x   >=   10 \n\t "), "x >= 10");
        // Regular strings preserve internal spaces (distinguishing `"a  b"` from `"a b"`).
        assert_eq!(one_line("s   ==   \"a  b\""), "s == \"a  b\"");
        assert_ne!(one_line("s == \"a  b\""), one_line("s == \"a b\""));
        // Escaped quotes and backslashes inside strings do not terminate the literal early.
        assert_eq!(
            one_line(r#"s  ==  "a \"  b\"  \\  c""#),
            r#"s == "a \"  b\"  \\  c""#
        );
        // Byte and C strings preserve internal whitespace.
        assert_eq!(one_line("b  ==  b\"a  b\""), "b == b\"a  b\"");
        assert_eq!(one_line("c  ==  c\"a  b\""), "c == c\"a  b\"");
        // Raw strings (with and without hashes, byte/C raw strings) preserve internal whitespace.
        assert_eq!(
            one_line(r##"s  ==  r#"a  "  b"#"##),
            r##"s == r#"a  "  b"#"##
        );
        assert_eq!(one_line(r##"s  ==  br#"a   b"#"##), r##"s == br#"a   b"#"##);
        assert_eq!(one_line(r##"s  ==  cr#"a   b"#"##), r##"s == cr#"a   b"#"##);
        // Identifier ending with `r` followed by `"` is not a raw string prefix.
        assert_eq!(one_line("bar  ==  \"a  b\""), "bar == \"a  b\"");
        // Char and byte-char literals preserve space without confusing lifetimes `'a` / `'static`.
        assert_eq!(one_line("c  ==  ' '"), "c == ' '");
        assert_eq!(one_line("b  ==  b' '"), "b == b' '");
        assert_eq!(
            one_line("fn  f<'a,  'static>(x:  &'a  str)  ->  bool"),
            "fn f<'a, 'static>(x: &'a str) -> bool"
        );
        // Multi-line strings stay single-line while remaining injective against literal `\n` and `↵`.
        assert_eq!(one_line("s == \"a  \n  b\""), "s == \"a  ↵n  b\"");
        assert_ne!(one_line("s == \"a\nb\""), one_line("s == \"a b\""));
        assert_ne!(one_line("r\"a\nb\""), one_line(r#"r"a\nb""#));
        assert_ne!(one_line("r\"a\rb\""), one_line(r#"r"a\rb""#));
        assert_ne!(one_line("r\"a\nb\""), one_line("r\"a↵nb\""));
        // Quotes inside line comments and nested block comments do not start string literals.
        assert_eq!(
            one_line("s  ==  /* \" */  \"a  b\""),
            "s == /* \" */ \"a  b\""
        );
        assert_ne!(
            one_line("s == /* \" */ \"a  b\""),
            one_line("s == /* \" */ \"a b\"")
        );
        assert_eq!(
            one_line("s == /* outer /* \" */ inner */ \"a  b\""),
            "s == /* outer /* \" */ inner */ \"a  b\""
        );
        assert_eq!(one_line("// \"\ns  ==  \"a  b\""), "// \" s == \"a  b\"");
        // Long string truncates cleanly at 100 chars with "...".
        let long = format!("s == \"{}\"", "a ".repeat(60));
        let truncated = one_line(&long);
        assert_eq!(truncated.chars().count(), 100);
        assert!(truncated.ends_with("..."));
    }

    #[test]
    fn weakened_checks_incompleteness_evaluation_reconciliation_and_markdown_dedup() {
        // 1. `WeakenedChecks::is_incomplete` boundaries.
        assert!(!WeakenedChecks::default().is_incomplete());
        assert!(
            !WeakenedChecks {
                not_evaluated: 3,
                skipped_reason: Some(WeakenedSkipReason::Disabled),
                ..WeakenedChecks::default()
            }
            .is_incomplete()
        );
        assert!(
            !WeakenedChecks {
                not_evaluated: 3,
                skipped_reason: Some(WeakenedSkipReason::SourceOnly),
                ..WeakenedChecks::default()
            }
            .is_incomplete()
        );
        assert!(
            WeakenedChecks {
                not_evaluated: 1,
                skipped_reason: None,
                ..WeakenedChecks::default()
            }
            .is_incomplete()
        );
        assert!(
            WeakenedChecks {
                incomplete: 1,
                ..WeakenedChecks::default()
            }
            .is_incomplete()
        );
        assert!(
            WeakenedChecks {
                pending_comparison: 1,
                ..WeakenedChecks::default()
            }
            .is_incomplete()
        );
        assert!(
            WeakenedChecks {
                evaluated: 1,
                skipped_reason: Some(WeakenedSkipReason::IncompatiblePreviousTests),
                ..WeakenedChecks::default()
            }
            .is_incomplete()
        );
        for reason in [
            WeakenedSkipReason::Disabled,
            WeakenedSkipReason::SourceOnly,
            WeakenedSkipReason::IncompatiblePreviousTests,
            WeakenedSkipReason::NoMatchingPreviousTests,
        ] {
            assert!(!reason.is_baseline_failure());
        }
        assert!(
            WeakenedChecks {
                skipped_reason: Some(WeakenedSkipReason::NoMatchingPreviousTests),
                ..WeakenedChecks::default()
            }
            .is_incomplete()
        );
        for reason in [
            WeakenedSkipReason::PreviousTestsFailed,
            WeakenedSkipReason::PreviousTestsTimedOut,
            WeakenedSkipReason::PreviousTestsUnable,
        ] {
            assert!(reason.is_baseline_failure());
            assert!(
                WeakenedChecks {
                    skipped_reason: Some(reason),
                    ..WeakenedChecks::default()
                }
                .is_incomplete()
            );
        }

        // 2. `Report::is_incomplete_evaluation` & `record_evaluation` for 0-run and >0-run cases.
        let mut empty_ok = Report::default();
        empty_ok.record_evaluation();
        assert!(!empty_ok.is_incomplete_evaluation());
        assert_eq!(empty_ok.evaluation, Some(Evaluation::NoSites));

        for mutate in [
            |r: &mut Report| r.interrupted = true,
            |r: &mut Report| r.sites = 1,
            |r: &mut Report| {
                r.skipped.push(SkippedSite::new(
                    Location::default(),
                    (1, 1),
                    SkipReason::ProbeCompileError,
                    None,
                ));
            },
            |r: &mut Report| r.mutants_not_built = 1,
            |r: &mut Report| r.mutants_not_evaluated = 1,
            |r: &mut Report| {
                r.weakened_checks = Some(WeakenedChecks {
                    skipped_reason: Some(WeakenedSkipReason::PreviousTestsFailed),
                    ..WeakenedChecks::default()
                });
            },
        ] {
            let mut rep = Report::default();
            mutate(&mut rep);
            rep.record_evaluation();
            assert!(rep.is_incomplete_evaluation(), "{rep:#?}");
            assert_eq!(rep.evaluation, Some(Evaluation::NoMutantsExecuted));
        }

        let base_complete = || Report {
            sites: 2,
            mutants_run: 4,
            mutants_killed: 4,
            ..Report::default()
        };
        let mut complete = base_complete();
        complete.weakened_checks = Some(WeakenedChecks {
            skipped_reason: Some(WeakenedSkipReason::Disabled),
            ..WeakenedChecks::default()
        });
        complete.record_evaluation();
        assert!(!complete.is_incomplete_evaluation());
        assert_eq!(complete.evaluation, None);
        assert!(complete.counts_reconcile());

        for mutate in [
            |r: &mut Report| r.interrupted = true,
            |r: &mut Report| r.mutants_not_built = 1,
            |r: &mut Report| r.mutants_not_evaluated = 1,
            |r: &mut Report| r.skipped_sites = 1,
            |r: &mut Report| r.timeout_rechecks.unconfirmed = 1,
            |r: &mut Report| r.survivor_breakdown.unchanged_not_compared = 1,
            |r: &mut Report| {
                r.weakened_checks = Some(WeakenedChecks {
                    sites: 1,
                    evaluated: 2,
                    killed: 2,
                    skipped_reason: Some(WeakenedSkipReason::IncompatiblePreviousTests),
                    ..WeakenedChecks::default()
                });
            },
            |r: &mut Report| {
                r.weakened_checks = Some(WeakenedChecks {
                    sites: 1,
                    evaluated: 1,
                    killed: 0,
                    not_evaluated: 2,
                    skipped_reason: Some(WeakenedSkipReason::PreviousTestsTimedOut),
                    ..WeakenedChecks::default()
                });
            },
        ] {
            let mut rep = base_complete();
            mutate(&mut rep);
            rep.record_evaluation();
            assert!(rep.is_incomplete_evaluation(), "{rep:#?}");
            assert_eq!(rep.evaluation, Some(Evaluation::Partial));
        }

        // 3. `Report::counts_reconcile` tight relational checks.
        let valid = Report {
            sites: 4,
            mutants_run: 6,
            mutants_killed: 4,
            mutants_survived: 2,
            suppressed: 1,
            survivor_breakdown: SurvivorBreakdown {
                reported: 1,
                suppressed: 1,
                ..SurvivorBreakdown::default()
            },
            findings: vec![Finding::Survivor {
                at: Location::default(),
                survivors: vec!["x".into()],
                witness: None,
                advice: None,
                change_since: None,
                likely_equivalent: None,
            }],
            weakened_checks: Some(WeakenedChecks {
                sites: 2,
                evaluated: 4,
                killed: 2,
                weakened: 1,
                suppressed: 1,
                ..WeakenedChecks::default()
            }),
            weakened: vec![Location::default()],
            ..Report::default()
        };
        assert!(valid.counts_reconcile());

        // `scoped_killed > scoped_run` (mutants_killed - wc.killed = 3 > mutants_run - wc.evaluated = 2)
        let mut bad_scoped = valid.clone();
        bad_scoped.weakened_checks.as_mut().unwrap().killed = 1;
        assert!(!bad_scoped.counts_reconcile());

        // `pending_comparison > beyond_survived`
        let mut bad_pending = valid.clone();
        bad_pending
            .weakened_checks
            .as_mut()
            .unwrap()
            .pending_comparison = 3;
        assert!(!bad_pending.counts_reconcile());

        // `weakened + suppressed + pending_comparison > beyond_survived`
        let mut bad_findings = valid.clone();
        bad_findings.suppressed = 2;
        bad_findings.weakened_checks.as_mut().unwrap().suppressed = 2;
        assert!(!bad_findings.counts_reconcile());

        let mut bad_combined = valid.clone();
        bad_combined
            .weakened_checks
            .as_mut()
            .unwrap()
            .pending_comparison = 1;
        assert!(!bad_combined.counts_reconcile());

        // `preexisting_unchanged` cannot exceed `beyond_survived - (weakened + suppressed)`
        let mut bad_preexisting = valid.clone();
        bad_preexisting.mutants_run = 7;
        bad_preexisting.mutants_survived = 3;
        bad_preexisting.survivor_breakdown.preexisting_unchanged = 1;
        assert!(!bad_preexisting.counts_reconcile());

        // `wc.incomplete > mutants_not_evaluated`
        let mut bad_incomplete = valid.clone();
        bad_incomplete.weakened_checks.as_mut().unwrap().incomplete = 1;
        assert!(!bad_incomplete.counts_reconcile());

        // `wc.sites == 0` with non-zero counts
        let mut bad_zero_sites = valid.clone();
        bad_zero_sites.weakened_checks = Some(WeakenedChecks {
            sites: 0,
            not_evaluated: 1,
            ..WeakenedChecks::default()
        });
        assert!(!bad_zero_sites.counts_reconcile());

        // Interrupted without `skipped_reason` requires `incomplete + not_evaluated <= mutants_not_evaluated`
        let mut bad_interrupted = valid.clone();
        bad_interrupted.interrupted = true;
        bad_interrupted.mutants_not_evaluated = 1;
        bad_interrupted.weakened_checks.as_mut().unwrap().incomplete = 1;
        bad_interrupted
            .weakened_checks
            .as_mut()
            .unwrap()
            .not_evaluated = 1;
        assert!(!bad_interrupted.counts_reconcile());

        // `wc.sites > sites`, `wc.evaluated > mutants_run`, `wc.killed > mutants_killed`
        let mut bad_sites = valid.clone();
        bad_sites.weakened_checks.as_mut().unwrap().sites = 4;
        assert!(bad_sites.counts_reconcile());
        bad_sites.weakened_checks.as_mut().unwrap().sites = 5;
        assert!(!bad_sites.counts_reconcile());

        let mut bad_weakened_len = valid.clone();
        bad_weakened_len.findings.clear();
        assert!(!bad_weakened_len.counts_reconcile());

        let mut bad_suppressed_len = valid.clone();
        bad_suppressed_len.suppressed = 0;
        assert!(!bad_suppressed_len.counts_reconcile());

        let mut bad_eval = valid.clone();
        bad_eval.weakened_checks.as_mut().unwrap().evaluated = 7;
        assert!(!bad_eval.counts_reconcile());

        let mut bad_killed = valid.clone();
        bad_killed.weakened_checks.as_mut().unwrap().killed = 5;
        assert!(!bad_killed.counts_reconcile());

        // 4. Summary rendering includes partial breakdown details with `skipped_reason` and
        // emits the breakdown line exactly once in Markdown / MarkdownSummary.
        let weak_loc = Location {
            file: "src/lib.rs".into(),
            line: 20,
            column: 5,
            code: "age >= 18".into(),
            ..Location::default()
        };
        let mut skipped_rep = valid;
        skipped_rep.weakened.clear();
        skipped_rep.findings.push(Finding::Survivor {
            at: Location {
                file: "src/lib.rs".into(),
                line: 10,
                column: 5,
                code: "scoped_2".into(),
                ..Location::default()
            },
            survivors: vec!["z".into()],
            witness: None,
            advice: None,
            change_since: None,
            likely_equivalent: None,
        });
        skipped_rep.findings.push(Finding::Survivor {
            at: weak_loc.clone(),
            survivors: vec!["y".into()],
            witness: None,
            advice: None,
            change_since: None,
            likely_equivalent: None,
        });
        skipped_rep.weakened.push(weak_loc);
        skipped_rep.weakened_checks = Some(WeakenedChecks {
            sites: 2,
            evaluated: 3,
            killed: 1,
            incomplete: 1,
            pending_comparison: 1,
            not_evaluated: 1,
            skipped_reason: Some(WeakenedSkipReason::IncompatiblePreviousTests),
            ..WeakenedChecks::default()
        });
        let md = render_markdown(&skipped_rep, false);
        let md_sum = render_markdown_summary(&skipped_rep, false);
        assert_eq!(md.matches("**Weakened-test checks**:").count(), 1, "{md}");
        assert_eq!(
            md_sum.matches("**Weakened-test checks**:").count(),
            1,
            "{md_sum}"
        );
        assert!(
            md.contains("- **Scoped changes**: 2 sites, 2 findings, 3 mutants run (3 killed)"),
            "{md}"
        );
        assert!(
            md.contains("3 evaluated (1 killed), 1 incomplete, 1 pending comparison, 1 skipped"),
            "{md}"
        );

        assert_eq!(
            format_weakened_checks_summary(&WeakenedChecks {
                skipped_reason: Some(WeakenedSkipReason::NoMatchingPreviousTests),
                ..WeakenedChecks::default()
            }),
            "skipped (no earlier tests matched the active test filter)"
        );
        assert_eq!(
            format_weakened_checks_summary(&WeakenedChecks {
                evaluated: 1,
                killed: 0,
                skipped_reason: Some(WeakenedSkipReason::PreviousTestsFailed),
                ..WeakenedChecks::default()
            }),
            "incomplete (earlier tests failed despite no production changes; 1 evaluated)"
        );
        assert_eq!(
            scoped_breakdown(
                &Report::default(),
                &WeakenedChecks {
                    sites: 2,
                    evaluated: 3,
                    killed: 1,
                    ..WeakenedChecks::default()
                }
            ),
            (0, 0, 0, 0)
        );
    }

    fn input_gap_with_count(survivor_count: u128) -> Finding {
        Finding::InputGap {
            at: Location {
                file: "src/lib.rs".into(),
                line: 1,
                column: 5,
                code: "len < cap".into(),
                item: "fits".into(),
                id: "input_gap|src/lib.rs|fits|len < cap|0".into(),
                ..Default::default()
            },
            survivors: vec!["`len < cap + 1`".into(), "`len < cap + 2`".into()],
            survivor_count,
            add_tests: vec!["`len` equal to `cap`".into()],
            observed: None,
            tests: vec![],
            verified: true,
            likely_equivalent: None,
        }
    }

    #[test]
    fn survivor_count_serialises_the_same_way_as_text_and_as_a_value_at_every_magnitude() {
        let above = u128::from(u64::MAX) + 1;
        for (count, number, exact) in [
            (1u128, 1u64, None),
            (24, 24, None),
            (u128::from(u64::MAX), u64::MAX, None),
            (above, u64::MAX, Some(above.to_string())),
            (u128::MAX, u64::MAX, Some(u128::MAX.to_string())),
        ] {
            let finding = input_gap_with_count(count);
            let streamed: serde_json::Value =
                serde_json::from_str(&serde_json::to_string(&finding).unwrap()).unwrap();
            let built = serde_json::to_value(&finding)
                .unwrap_or_else(|err| panic!("count {count} as a value: {err}"));
            assert_eq!(streamed, built, "count {count}");
            assert_eq!(built["survivor_count"], serde_json::json!(number));
            assert!(built["survivor_count"].is_u64(), "count {count}: {built}");
            assert_eq!(
                built.get("survivor_count_exact").and_then(|v| v.as_str()),
                exact.as_deref(),
                "count {count}: {built}"
            );
            // The other fields keep their places around it.
            assert_eq!(built["kind"], "input_gap");
            assert_eq!(built["file"], "src/lib.rs");
            assert_eq!(built["survivors"].as_array().map(Vec::len), Some(2));

            let report = Report {
                package: "p".into(),
                sites: 1,
                findings: vec![finding],
                ..Report::default()
            };
            let sarif: serde_json::Value = serde_json::from_str(&render_sarif(&report)).unwrap();
            let props = &sarif["runs"][0]["results"][0]["properties"];
            assert_eq!(props["survivorCount"], serde_json::json!(number), "{props}");
            assert_eq!(
                props.get("survivorCountExact").and_then(|v| v.as_str()),
                exact.as_deref(),
                "{props}"
            );
        }
    }

    // ── Markdown: project text must not become markup ────────────────────────────

    /// A Markdown line without its code spans, as CommonMark delimits them: a run of N
    /// backticks opens a span that the next run of exactly N closes, and outside a span a
    /// backslash takes the next character out of play. Runs that nothing closes stay.
    fn outside_code_spans(line: &str) -> String {
        let chars: Vec<char> = line.chars().collect();
        let mut out = String::new();
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == '\\' && i + 1 < chars.len() {
                out.push(chars[i]);
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if chars[i] != '`' {
                out.push(chars[i]);
                i += 1;
                continue;
            }
            let run = chars[i..].iter().take_while(|c| **c == '`').count();
            let mut j = i + run;
            let mut close = None;
            while j < chars.len() {
                if chars[j] == '`' {
                    let len = chars[j..].iter().take_while(|c| **c == '`').count();
                    if len == run {
                        close = Some(j + len);
                        break;
                    }
                    j += len;
                } else {
                    j += 1;
                }
            }
            match close {
                Some(end) => i = end,
                None => {
                    out.extend(std::iter::repeat_n('`', run));
                    i += run;
                }
            }
        }
        out
    }

    /// What a Markdown document amounts to as markup, apart from the words in it: per
    /// line, how it opens a block, which characters are live outside its code spans, how
    /// many places would turn into links or mentions, and how a table row splits.
    fn markup_shape(markdown: &str) -> Vec<String> {
        markdown
            .lines()
            .map(|line| {
                if matches!(line, "<details>" | "</details>" | "---")
                    || (line.starts_with("<summary>") && line.ends_with("</summary>"))
                {
                    return line.to_string();
                }
                let (opener, rest) = if let Some(rest) = line.strip_prefix("- ") {
                    ("- ", rest)
                } else if let Some(rest) = line.strip_prefix("> ") {
                    ("> ", rest)
                } else if let Some(rest) = line.strip_prefix("| ") {
                    ("| ", rest)
                } else {
                    let hashes = line.chars().take_while(|c| *c == '#').count();
                    if hashes > 0 && line[hashes..].starts_with(' ') {
                        line.split_at(hashes + 1)
                    } else {
                        ("", line)
                    }
                };
                let plain = outside_code_spans(rest);
                let mut live = String::new();
                let mut escaped = false;
                for ch in plain.chars() {
                    if escaped {
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if "<>[]*_~`".contains(ch) || (ch == '|' && opener != "| ") {
                        live.push(ch);
                    }
                }
                let lower = plain.to_ascii_lowercase();
                let linked = lower.matches('@').count()
                    + lower.matches("://").count()
                    + lower.matches("www.").count();
                // What would open a block of its own right after the opener. Read from
                // the line as it is: a code span there comes first, and what follows it
                // opens nothing.
                let first = rest.chars().next();
                let digits = rest.chars().take_while(char::is_ascii_digit).count();
                let starts_block = matches!(first, Some('#' | '>' | '+' | '-' | '=' | ' '))
                    || (digits > 0 && rest[digits..].starts_with(['.', ')']));
                // A table row is cut at its pipes before anything else is read. Both ways
                // of reading `\\|` are counted: in pairs from the left, and by the one
                // character before the pipe.
                let (mut by_pairs, mut by_last) = (0, 0);
                if opener == "| " {
                    let raw: Vec<char> = rest.chars().collect();
                    let mut k = 0;
                    while k < raw.len() {
                        if raw[k] == '\\' && k + 1 < raw.len() {
                            k += 2;
                            continue;
                        }
                        by_pairs += usize::from(raw[k] == '|');
                        k += 1;
                    }
                    by_last = (0..raw.len())
                        .filter(|&k| raw[k] == '|' && (k == 0 || raw[k - 1] != '\\'))
                        .count();
                }
                format!(
                    "{opener}live={live} linked={linked} block={starts_block} cells={by_pairs}/{by_last}"
                )
            })
            .collect()
    }

    const MARKDOWN_FIELDS: [&str; 14] = [
        "package",
        "file",
        "code",
        "survivor",
        "observed",
        "test_name",
        "add_test",
        "effect",
        "witness_call",
        "advice",
        "likely_reason",
        "skip_diagnostic",
        "list_into",
        "package_error",
    ];

    /// A report, rendered, in which `text` stands in one field that comes from the
    /// analysed project.
    fn markdown_with(field: &str, text: &str, compact: bool, workspace: bool) -> String {
        let at = |code: &str| Location {
            file: if field == "file" { text } else { "src/lib.rs" }.into(),
            line: 3,
            column: 5,
            code: code.into(),
            item: "fee".into(),
            id: "survivor|src/lib.rs|fee|amount * rate|0".into(),
            ..Default::default()
        };
        let pick = |name: &str, otherwise: &str| -> String {
            if field == name { text } else { otherwise }.to_string()
        };
        let witness = VerifiedWitness {
            call: pick("witness_call", "fee(2, 3)"),
            original: "6".into(),
            mutant: "5".into(),
            assertion: "assert_eq!(fee(2, 3), 6)".into(),
            field: None,
            guidance: None,
            individually_killed: None,
            in_test: None,
            in_test_line: None,
            in_test_column: None,
        };
        let mut report = Report {
            package: pick("package", "demo"),
            sites: 4,
            findings: vec![
                Finding::InputGap {
                    at: at(&pick("code", "age >= 18")),
                    survivors: vec![format!("`{}`", pick("survivor", "age >= 19"))],
                    survivor_count: 3,
                    add_tests: vec![pick("add_test", "`age` = 18 (the original gives true)")],
                    observed: Some(pick(
                        "observed",
                        "nearest values the tests passed: `age` = 17, 20",
                    )),
                    tests: vec![pick("test_name", "tests::adult_is_eligible")],
                    verified: true,
                    likely_equivalent: None,
                },
                Finding::AssertionGap {
                    at: at("amount * rate"),
                    survivors: vec!["`amount + rate`".into(), "`amount - rate`".into()],
                    tests: vec![pick("test_name", "tests::fee_runs")],
                    effects: vec![pick("effect", "`total` is 6 where the original has 5")],
                    effects_of: Some("`amount + rate`".into()),
                    effects_missing: None,
                    witness: Some(witness.clone()),
                    likely_equivalent: None,
                },
                Finding::Survivor {
                    at: at("x.floor()"),
                    survivors: vec!["`x.trunc()`".into()],
                    witness: None,
                    change_since: None,
                    advice: Some(pick("advice", "add a test with a negative `x`")),
                    likely_equivalent: None,
                },
                Finding::Survivor {
                    at: at("y.floor()"),
                    survivors: vec!["`y.trunc()`".into()],
                    witness: None,
                    change_since: None,
                    advice: None,
                    likely_equivalent: Some(LikelyEquivalent {
                        reason: pick("likely_reason", "`y` is never negative here"),
                        ignore_comment: "// tmt:ignore[survivor@5:trunc] <reason>".into(),
                    }),
                },
            ],
            ..Report::default()
        };
        if matches!(field, "skip_diagnostic" | "list_into") {
            report.findings.clear();
            report.mutants = Some(vec![Candidate {
                rule: "comparison-boundary",
                what: "amount * rate".into(),
                into: pick("list_into", "amount + rate"),
                requires_rebuild: false,
                edits: vec![CandidateEdit {
                    file: "src/lib.rs".into(),
                    line: 3,
                    column: 5,
                    start: 10,
                    end: 23,
                    before: "amount * rate".into(),
                    replacement: "amount + rate".into(),
                }],
            }]);
            report.skipped = vec![SkippedSite {
                at: at("macro_rules! m"),
                end_line: 3,
                end_column: 9,
                reason: SkipReason::UnparseableSource,
                diagnostic: Some(pick("skip_diagnostic", "expected one of `!` or `::`")),
            }];
        }
        let errors = vec![(
            "other".to_string(),
            pick("package_error", "baseline tests failed"),
        )];
        match (workspace, compact) {
            (false, false) => render_markdown(&report, true),
            (false, true) => render_markdown_summary(&report, true),
            (true, false) => render_workspace_markdown(&[report], &errors, true, false),
            (true, true) => render_workspace_markdown_summary(&[report], &errors, true, false),
        }
    }

    /// The text is rendered three ways: as it is, after a backtick that would close a
    /// span the report opened, and before one that would open a span of its own.
    fn assert_text_stays_text(field: &str, text: &str, compact: bool, workspace: bool) {
        let plain = markup_shape(&markdown_with(field, "benign", compact, workspace));
        for given in [text.to_string(), format!("a` {text}"), format!("{text} `b")] {
            let rendered = markdown_with(field, &given, compact, workspace);
            let shape = markup_shape(&rendered);
            assert_eq!(
                shape, plain,
                "{given:?} in `{field}` (compact {compact}, workspace {workspace}) is read as markup:\n{rendered}"
            );
        }
    }

    #[test]
    fn markdown_escaping_pict_table() {
        // formal/pict/markdown_escaping.pict, with its seed rows.
        let table = include_str!("../tests/data/markdown_escaping.pict.tsv");
        let mut lines = table.lines();
        assert_eq!(lines.next(), Some("field\tpayload\tmode\tscope"));
        let mut rows = 0;
        for line in lines.filter(|line| !line.trim().is_empty()) {
            rows += 1;
            let cols: Vec<&str> = line.split('\t').collect();
            let [field, payload, mode, scope] = cols[..] else {
                panic!("row: {line}");
            };
            assert!(MARKDOWN_FIELDS.contains(&field), "row: {line}");
            let text = match payload {
                "backtick" => "PWNED`x",
                "backtick_run" => "PWNED``` x ``",
                "details_close" => "</details>PWNED",
                "link" => "[PWNED](https://e.example/x)",
                "image" => "![PWNED](https://e.example/p.png)",
                "html_img" => "<img src=https://e.example/p.png>PWNED",
                "pipe" => "PWNED | a | b",
                "backslash_pipe" => "PWNED\\| a \\\\| b \\\\\\| c",
                "autolink" => "PWNED https://e.example/x www.e.example <https://e.example>",
                "mention" => "@PWNED",
                "heading" => "# PWNED",
                "emphasis" => "**PWNED** _x_ ~~y~~",
                "comment_open" => "<!-- PWNED",
                other => panic!("payload {other}"),
            };
            let compact = match mode {
                "markdown" => false,
                "markdown_summary" => true,
                other => panic!("mode {other}"),
            };
            let workspace = match scope {
                "single" => false,
                "workspace" => true,
                other => panic!("scope {other}"),
            };
            assert_text_stays_text(field, text, compact, workspace);
        }
        assert_eq!(rows, 182);
    }

    #[test]
    fn markdown_keeps_the_look_of_a_finding_without_markup_in_it() {
        let md = markdown_with("none", "", false, false);
        for expected in [
            "- passes every test as: `age >= 19` (+2 more)  \\[re-run: tests pass\\]",
            "- nearest values the tests passed: `age` = 17, 20",
            "- reached by: tests::adult\\_is\\_eligible",
            "- add a test with `age` = 18 (the original gives true)",
            "- verified on `fee(2, 3)`: original returned 6, mutant returned 5",
            "- add a test with `assert_eq!(fee(2, 3), 6)`",
            // Whatever would mention someone or become a link is shown as code, whole.
            "- `suppress with: // tmt:ignore[survivor@5:trunc] <reason>`",
        ] {
            assert!(md.contains(expected), "missing {expected:?} in:\n{md}");
        }
    }

    /// Text that starts with a code span of spaces is no block: the span is read
    /// before anything after it (a case the property test found).
    #[test]
    fn a_code_span_of_spaces_at_the_start_opens_no_block() {
        for field in MARKDOWN_FIELDS {
            for compact in [false, true] {
                assert_text_stays_text(field, "` `", compact, field == "package_error");
            }
        }
    }

    #[test]
    fn weakened_capped_reconciles_marks_partial_and_renders_across_formats() {
        let mut r = Report {
            package: "demo".into(),
            sites: 5,
            mutants_run: 4,
            mutants_killed: 3,
            mutants_survived: 1,
            survivor_breakdown: SurvivorBreakdown {
                reported: 1,
                ..Default::default()
            },
            findings: vec![Finding::AssertionGap {
                at: Location {
                    file: "src/lib.rs".into(),
                    line: 10,
                    column: 5,
                    code: "x >= 10".into(),
                    item: "alpha".into(),
                    id: "assertion_gap|src/lib.rs|alpha|x >= 10|0".into(),
                    ..Default::default()
                },
                survivors: vec!["`>=` -> `>`".into()],
                tests: vec!["tests::alpha".into()],
                effects: vec![],
                effects_of: None,
                effects_missing: None,
                witness: None,
                likely_equivalent: None,
            }],
            weakened: vec![Location {
                file: "src/lib.rs".into(),
                line: 10,
                column: 5,
                code: "x >= 10".into(),
                item: "alpha".into(),
                id: "assertion_gap|src/lib.rs|alpha|x >= 10|0".into(),
                ..Default::default()
            }],
            weakened_checks: Some(WeakenedChecks {
                sites: 3,
                evaluated: 2,
                killed: 1,
                weakened: 1,
                suppressed: 0,
                incomplete: 0,
                pending_comparison: 0,
                not_evaluated: 5,
                skipped_reason: Some(WeakenedSkipReason::Capped),
                narrowed_to_changed_fns: true,
                narrowed_out_sites: 2,
                narrowed_out_mutants: 1,
            }),
            ..Report::default()
        };
        r.record_evaluation();
        assert!(r.counts_reconcile());
        assert_eq!(r.evaluation, Some(Evaluation::Partial));
        assert!(!WeakenedSkipReason::Capped.is_baseline_failure());
        assert!(r.weakened_checks.as_ref().unwrap().is_incomplete());

        let text = render_text(&r, false);
        assert!(text.contains("capped"), "{text}");
        assert!(
            text.contains("narrowed to changed test functions"),
            "{text}"
        );
        assert!(text.contains("1 weakened"), "{text}");
        assert!(text.contains("5 skipped"), "{text}");
        assert!(text.contains("2 sites and 1 mutant excluded"), "{text}");

        let md = render_markdown(&r, false);
        assert!(md.contains("capped"), "{md}");
        let mds = render_markdown_summary(&r, false);
        assert!(mds.contains("capped"), "{mds}");
        let json: serde_json::Value = serde_json::to_value(&r).unwrap();
        assert_eq!(json["weakened_checks"]["skipped_reason"], "capped");
        assert_eq!(json["weakened_checks"]["narrowed_to_changed_fns"], true);

        let suppressed_summary = format_weakened_checks_summary(&WeakenedChecks {
            sites: 2,
            evaluated: 2,
            killed: 1,
            weakened: 0,
            suppressed: 1,
            not_evaluated: 3,
            skipped_reason: Some(WeakenedSkipReason::Capped),
            ..WeakenedChecks::default()
        });
        assert!(
            suppressed_summary.contains("1 suppressed"),
            "{suppressed_summary}"
        );

        let narrowed_zero_excluded = format_weakened_checks_summary(&WeakenedChecks {
            sites: 1,
            evaluated: 1,
            killed: 1,
            narrowed_to_changed_fns: true,
            narrowed_out_sites: 0,
            narrowed_out_mutants: 0,
            ..WeakenedChecks::default()
        });
        assert!(
            narrowed_zero_excluded.contains("narrowed to changed test functions")
                && !narrowed_zero_excluded.contains("excluded"),
            "{narrowed_zero_excluded}"
        );

        let narrowed_zero_sites_some_mutants = format_weakened_checks_summary(&WeakenedChecks {
            sites: 1,
            evaluated: 1,
            killed: 1,
            narrowed_to_changed_fns: true,
            narrowed_out_sites: 0,
            narrowed_out_mutants: 2,
            ..WeakenedChecks::default()
        });
        assert!(
            narrowed_zero_sites_some_mutants.contains("0 sites and 2 mutants excluded"),
            "{narrowed_zero_sites_some_mutants}"
        );

        // Path B: narrowed to a site that produced zero runnable mutants (`Planned::Nothing`)
        // with zero scoped sites must be `Partial` (not `NoMutantsExecuted`).
        let mut path_b = Report {
            sites: 1,
            mutants_run: 0,
            weakened_checks: Some(WeakenedChecks {
                sites: 1,
                narrowed_to_changed_fns: true,
                narrowed_out_sites: 1,
                narrowed_out_mutants: 2,
                ..WeakenedChecks::default()
            }),
            ..Report::default()
        };
        path_b.record_evaluation();
        assert_eq!(path_b.evaluation, Some(Evaluation::Partial));
    }

    proptest::proptest! {
        // A failing case is in the message; no seed file is written into the repository.
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 256,
            failure_persistence: None,
            ..proptest::prelude::ProptestConfig::default()
        })]
        #[test]
        fn markdown_reads_no_project_text_as_markup(
            field in proptest::sample::select(&MARKDOWN_FIELDS[..]),
            pieces in proptest::collection::vec(
                proptest::sample::select(&[
                    "`", "``", "```", " ", "\\", "|", "\\|", "<", ">", "</details>", "<details>",
                    "<img src=x>", "<!--", "-->", "[", "]", "(", ")", "![", "](https://e.example)",
                    "*", "**", "_", "~~", "#", "# ", "- ", "> ", "1. ", "@you", "https://e.example",
                    "www.e.example", "&lt;", "&#60;", "a", "B", "0", "é", "\n", "    ",
                ][..]),
                0..12,
            ),
            compact in proptest::bool::ANY,
            workspace in proptest::bool::ANY,
        ) {
            let text: String = pieces.concat();
            let workspace = workspace || field == "package_error";
            assert_text_stays_text(field, &text, compact, workspace);
        }
    }
}
