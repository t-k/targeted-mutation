//! Runs the whole pipeline on a cargo package:
//! copy -> instrument -> build once -> trace run -> plan -> run the infected mutants.
//!
//! The user's tree is never modified: everything happens in a copy under
//! `<target dir>/tmt/`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::checkpoint::{Checkpoint, Phase};
use crate::instrument::{self, Fixed, RUNTIME_MOD, Rendered, Site, SiteKind, TargetCfg};
use crate::output_fixture::{self, Fixture};
use crate::plan::{self, Mutation};
use crate::propagation::Change;
use crate::report::{self, Finding, Report};
use crate::scope::{self, Separators};
use crate::trace::Trace;
use crate::work_lock::WorkLock;
use crate::{git_index, leftovers, progress, reverts, witness};

pub(crate) use runner::output_interruptible;
pub use runner::summarize_baseline_log;

/// Structured error returned when baseline test execution fails or exceeds its timeout budget.
#[derive(Debug)]
pub enum BaselineError {
    Timeout {
        diagnostic: Box<report::BaselineTimeoutDiagnostic>,
        wrapper_grace_outcomes: Option<report::WrapperGraceOutcomes>,
        message: String,
    },
    Failed {
        diagnostic: Box<report::BaselineFailureDiagnostic>,
        wrapper_grace_outcomes: Option<report::WrapperGraceOutcomes>,
        message: String,
    },
}

impl BaselineError {
    /// Converts this baseline error into a structured JSON-serializable report.
    pub fn to_report(&self) -> report::BaselineErrorReport {
        match self {
            Self::Timeout {
                diagnostic,
                wrapper_grace_outcomes,
                message,
            } => report::BaselineErrorReport {
                schema_version: report::SCHEMA_VERSION,
                package: diagnostic.package.clone(),
                evaluation: report::Evaluation::BaselineFailed,
                error: message.clone(),
                wrapper_grace_outcomes: *wrapper_grace_outcomes,
                baseline_timeout: Some((**diagnostic).clone()),
                baseline_failure: None,
            },
            Self::Failed {
                diagnostic,
                wrapper_grace_outcomes,
                message,
            } => report::BaselineErrorReport {
                schema_version: report::SCHEMA_VERSION,
                package: diagnostic.package.clone(),
                evaluation: report::Evaluation::BaselineFailed,
                error: message.clone(),
                wrapper_grace_outcomes: *wrapper_grace_outcomes,
                baseline_timeout: None,
                baseline_failure: Some((**diagnostic).clone()),
            },
        }
    }
}

impl std::fmt::Display for BaselineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout { message, .. } | Self::Failed { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for BaselineError {}

/// A package has nothing `cargo tmt` could change, or no tests to run against a change.
/// An error for a package that was asked for by name; a run of a whole workspace leaves
/// such a member out.
#[derive(Clone, Debug)]
pub struct NothingToRun {
    pub reason: NothingToRunReason,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NothingToRunReason {
    NoLibOrBin,
    NoTestBinaries,
}

impl std::fmt::Display for NothingToRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NothingToRun {}

fn round_millis(d: Duration) -> f64 {
    (d.as_secs_f64() * 1000.0).round() / 1000.0
}

fn format_baseline_timings_section(
    completed: &[report::BaselineTimingEntry],
    failed_runner: &str,
    failed_elapsed: f64,
    failed_label: &str,
    total: usize,
) -> String {
    if completed.is_empty() && total <= 1 {
        return String::new();
    }
    const MAX_DISPLAY: usize = 10;
    let mut out = format!(
        "\nbaseline timings ({}/{} completed):",
        completed.len(),
        total
    );
    for entry in completed.iter().take(MAX_DISPLAY) {
        out.push_str(&format!(
            "\n  {}: {:.3}s",
            entry.runner, entry.elapsed_seconds
        ));
    }
    if completed.len() > MAX_DISPLAY {
        out.push_str(&format!(
            "\n  ... and {} more completed",
            completed.len() - MAX_DISPLAY
        ));
    }
    let prefix = if failed_label == "timed out" { ">" } else { "" };
    out.push_str(&format!(
        "\n  {failed_runner}: {prefix}{failed_elapsed:.3}s ({failed_label})"
    ));
    out
}

fn format_log_summary_section(summary: &[String]) -> String {
    if summary.is_empty() {
        return String::new();
    }
    let mut out = String::from("\nlog summary:");
    for line in summary {
        out.push_str("\n  ");
        out.push_str(line);
    }
    out
}

#[derive(Clone)]
pub struct Options {
    /// Directory of the package (or workspace) to analyse.
    pub dir: PathBuf,
    pub package: Option<String>,
    /// Return source candidates without running a build.
    pub list: bool,
    /// Run every member's tests against the selected package.
    pub test_workspace: bool,
    /// Re-run the tests against one survivor per input gap to confirm the prediction.
    pub verify: bool,
    /// Where to put the copy and its build. Default: `<target dir>/tmt`.
    pub work_dir: Option<PathBuf>,
    /// Progress lines on stderr.
    pub progress: bool,
    /// Analyse only code changed since this git revision (plus untracked files).
    pub since: Option<String>,
    /// Strategy for unchanged-line weakened-test checks under `--since`.
    pub weakened_tests: crate::weakened_scope::WeakenedTestsMode,
    /// Maximum number of unchanged-line weakened-test mutants to evaluate (`--max-weakened-mutants`).
    pub max_weakened_mutants: Option<usize>,
    /// Analyse only these lines: `FILE:FROM-TO`, with `FILE` relative to the package.
    pub lines: Vec<String>,
    /// Package-relative glob patterns of files to exclude from mutation.
    pub exclude_files: Vec<String>,
    /// Findings listed in this file are not reported.
    pub baseline: Option<PathBuf>,
    /// Write the findings of this run to this file, as a baseline for later runs.
    pub write_baseline: Option<PathBuf>,
    /// Other workspace packages whose tests are run too.
    pub also_test: Vec<String>,
    /// Run the tests of every workspace package that depends on the analysed one.
    pub dependents: bool,
    /// Trace surviving mutants to say what they change in the tests.
    pub effects: bool,
    /// Seconds available to start traces for this package.
    pub effects_budget: Option<u64>,
    /// Allow a speed hint for human-readable output.
    pub speed_hint: bool,
    /// Build and run, one by one, the mutants that cannot be switched at run time.
    pub rebuild: bool,
    /// Rust expressions used as the payload of a Result error mutation.
    pub error_values: Vec<String>,
    pub source_only: bool,
    pub literal_operators: bool,
    pub shard: Option<report::Shard>,
    pub nextest: Option<report::Nextest>,
    pub test_selection: TestSelection,
    /// Optimisation level to build the tests with, instead of the profile's own.
    pub opt_level: Option<u8>,
    /// Override the time allowed for each test runner under a mutant.
    pub timeout_seconds: Option<u64>,
    /// Override the time allowed for each baseline trace invocation.
    pub baseline_timeout_seconds: Option<u64>,
    pub baseline_jobs: usize,
    pub serial_timeout_rechecks: bool,
    pub wrapper_grace: Duration,
    /// Run this many surviving mutants against all tests and record the tests twice.
    pub audit: Option<usize>,
    /// Cargo's choice of features and of the lock file, the same for every cargo command.
    pub cargo: CargoConfig,
    /// How many mutants to run at the same time.
    pub jobs: usize,
    /// Copy every file of the workspace, including the ones git ignores.
    pub all_files: bool,
    pub git_index: bool,
    pub copy_fixtures: Vec<PathBuf>,
    pub copy_fixture_excludes: Vec<PathBuf>,
    pub output_fixtures: Vec<Fixture>,
    pub stage_external: Vec<StageExternal>,
    /// The mutation rules to look at (`--rule`, `--exclude-rule`).
    pub rules: crate::rules::RuleFilter,
    pub checkpoint: bool,
    /// Keep the checkpoint in this file (absolute) and not in the work directory.
    pub checkpoint_file: Option<PathBuf>,
    /// Also run the doc tests (slow: rustdoc recompiles them for every mutant they reach).
    pub doc: bool,
}

#[derive(Clone, Default)]
pub struct TestSelection {
    pub isolate: bool,
    pub lib: bool,
    pub bins: bool,
    pub integration_tests: Vec<String>,
    pub targets: Vec<String>,
    pub include: Vec<String>,
    pub filter: Vec<String>,
    pub exclude: Vec<String>,
    pub include_ignored: bool,
    pub wrapper: Option<PathBuf>,
}

impl TestSelection {
    pub(crate) fn has_target_filters(&self) -> bool {
        self.lib || self.bins || !self.integration_tests.is_empty() || !self.targets.is_empty()
    }

    pub(crate) fn is_narrowing(&self) -> bool {
        self.has_target_filters()
            || !self.include.is_empty()
            || !self.filter.is_empty()
            || !self.exclude.is_empty()
    }

    fn enabled(&self) -> bool {
        self.isolate
            || self.has_target_filters()
            || !self.include.is_empty()
            || !self.filter.is_empty()
            || !self.exclude.is_empty()
            || self.include_ignored
            || self.wrapper.is_some()
    }

    /// Whether tests are selected one by one, not only the binaries they are in.
    fn picks_tests(&self) -> bool {
        self.isolate
            || !self.include.is_empty()
            || !self.filter.is_empty()
            || !self.exclude.is_empty()
            || self.include_ignored
    }

    pub(crate) fn matches_test(&self, test: &str, was_ignored: bool) -> bool {
        if was_ignored && !self.include_ignored {
            return false;
        }
        if self.exclude.iter().any(|name| name == test) {
            return false;
        }
        if !self.include.is_empty() || !self.filter.is_empty() {
            let exact = self.include.iter().any(|name| name == test);
            let partial = self.filter.iter().any(|pat| test.contains(pat));
            if !exact && !partial {
                return false;
            }
        }
        true
    }
}

/// The checkpoint in a work directory, where `--checkpoint` names no file.
const CHECKPOINT_FILE: &str = "checkpoint.jsonl";
pub use crate::checkpoint::{check_named as check_checkpoint_file, files_of as checkpoint_files};
pub use crate::report::CargoConfig;
pub use workcopy::StageExternal;

impl CargoConfig {
    /// The arguments that say the same to `cargo metadata`, `cargo test` and rustdoc.
    pub fn flags(&self) -> Vec<String> {
        let mut flags = vec![];
        if !self.features.is_empty() {
            flags.extend(["--features".to_string(), self.features.join(",")]);
        }
        for (on, flag) in [
            (self.all_features, "--all-features"),
            (self.no_default_features, "--no-default-features"),
            (self.locked, "--locked"),
        ] {
            if on {
                flags.push(flag.to_string());
            }
        }
        flags
    }
}

/// How far from an error to look for the probe that caused it (a probe can break type
/// inference a few lines further down).
const NEARBY_LINES: usize = 6;
/// File that marks a directory as tmt's own working directory.
const WORK_MARKER: &str = ".tmt-work-dir";
/// Name under which the crate root re-declares `std` for the runtime module.
const STD_ALIAS: &str = "__tmt_std";
/// More rebuilds than this means the blame logic is not converging.
const MAX_REPAIR_ROUNDS: usize = 40;
/// Above this many tests, run the whole binary instead of passing names.
const MAX_TEST_FILTERS: usize = 200;

mod cargo;
mod cpu_time;
mod effects;
mod harness;
mod lint_cap;
mod repair_cache;
mod runner;
mod scope_blame;
mod session;
mod stages;
mod witness_runner;
mod workcopy;

use cargo::*;
use harness::Harnesses;
use lint_cap::*;
use runner::*;
use scope_blame::*;
use session::*;
use stages::{Stage, StageClock};
use witness_runner::*;
use workcopy::*;

struct SourceFile {
    /// Path relative to the package directory, for reports.
    display: String,
    /// Path inside the working copy.
    path: PathBuf,
    owners: BTreeSet<PathBuf>,
    /// The roots of every target that compiles the file, of whatever package: each
    /// build of a change to it has to compile it in all of their units that are built.
    compiled_by: BTreeSet<PathBuf>,
    original: String,
    lines: scope::LineIndex,
    sites: Vec<Site>,
    /// Sites whose mutants are built one by one.
    rebuild_sites: Vec<Site>,
    /// Where every site of the file is, also those a run of a part leaves out: findings
    /// are numbered by these.
    places: Vec<SitePlace>,
    rendered: Option<Rendered>,
}

fn write_rendered(
    file: &mut SourceFile,
    state: &WorkCopy,
    suffix: &str,
    disabled: &HashSet<u32>,
    newly_disabled: &HashSet<u32>,
) -> Result<()> {
    if file.rendered.is_none()
        || file
            .sites
            .iter()
            .any(|site| newly_disabled.contains(&site.id))
    {
        file.rendered = Some(instrument::render(&file.original, &file.sites, &|id| {
            !disabled.contains(&id)
        }));
    }
    let rendered = file.rendered.as_ref().expect("rendered before writing");
    if suffix.is_empty() {
        state.write(&file.path, &rendered.text)
    } else {
        state.write(&file.path, &format!("{}{suffix}", rendered.text))
    }
}

#[derive(Clone, Copy)]
struct WorkspaceShard {
    offset: usize,
    total: usize,
    member_total: usize,
}

struct CatalogueSnapshot {
    path: PathBuf,
    ready: std::cell::Cell<bool>,
    _lock: WorkLock,
}

struct WorkspaceBatch<'a> {
    shared_target: Option<PathBuf>,
    target_lock: Option<Arc<WorkLock>>,
    metadata: &'a Metadata,
    work: &'a Path,
    catalogue: Option<CatalogueSnapshot>,
    speed_hint_shown: std::cell::Cell<bool>,
}

/// Returns the Cargo package name that `run` would select for `dir` when no `--package`
/// is given (including a single-member virtual workspace with glob `members`).
pub fn select_single_package_name(dir: &Path, cargo: &CargoConfig) -> Option<String> {
    let canon = dir.canonicalize().ok()?;
    let metadata = cargo_metadata(&canon, cargo).ok()?;
    metadata
        .packages
        .iter()
        .find(|p| p.manifest_path.parent() == Some(canon.as_path()))
        .or(match &metadata.packages[..] {
            [only] => Some(only),
            _ => None,
        })
        .map(|p| p.name.clone())
}

/// Collect the original aggregate report for callers that want it.
pub fn run_packages(options: &Options, names: &[String]) -> Result<Vec<(String, Result<Report>)>> {
    run_packages_with(options, names, |_, base| Ok(base.clone()))
}

/// Collect the aggregate report, allowing per-package option customisation (e.g. from `tmt.toml`).
pub fn run_packages_with(
    options: &Options,
    names: &[String],
    options_for_package: impl FnMut(&str, &Options) -> Result<Options>,
) -> Result<Vec<(String, Result<Report>)>> {
    let mut reports = vec![];
    run_packages_each_with(options, names, options_for_package, |name, result| {
        reports.push((name, result));
        Ok(())
    })?;
    Ok(reports)
}

/// Emit each completed package before starting the next one.
pub fn run_packages_each(
    options: &Options,
    names: &[String],
    completed: impl FnMut(String, Result<Report>) -> Result<()>,
) -> Result<()> {
    run_packages_each_with(options, names, |_, base| Ok(base.clone()), completed)
}

fn ensure_package_dir(given: &Path, canonical: &Path, workspace_mode: bool) -> Result<()> {
    if !canonical.is_file() {
        return Ok(());
    }
    let given_text = crate::report::sanitize_inline(&given.display().to_string());
    let manifest_name = std::ffi::OsStr::new("Cargo.toml");
    let manifest_path = if given.file_name() == Some(manifest_name) {
        Some(given)
    } else if canonical.file_name() == Some(manifest_name) {
        Some(canonical)
    } else {
        None
    };
    if let Some(manifest) = manifest_path {
        let parent = manifest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ".".to_string());
        let parent_text = crate::report::sanitize_inline(&parent);
        bail!(
            "`{given_text}` is a Cargo manifest file, not a directory; pass its parent directory `{parent_text}` instead"
        );
    }
    let target_kind = if workspace_mode {
        "workspace/package directory"
    } else {
        "package directory"
    };
    bail!(
        "`{given_text}` is a file, not a Cargo package directory; pass the {target_kind} and `--lines <path-relative-to-package-or-workspace>` to analyse a single file"
    );
}

/// The members of a workspace that a run is about: those that `names` give, or all.
fn selected_members(metadata: &Metadata, names: &[String]) -> Result<BTreeSet<String>> {
    if names.is_empty() {
        return Ok(metadata.packages.iter().map(|p| p.name.clone()).collect());
    }
    (names.iter())
        .map(|spec| {
            find_package(&metadata.packages, spec)
                .map(|package| package.name.clone())
                .ok_or_else(|| anyhow!(no_such_package(&metadata.packages, spec)))
        })
        .collect()
}

/// The directory that holds the work directories of the members of a workspace.
fn workspace_work_dir(options: &Options, metadata: &Metadata) -> PathBuf {
    (options.work_dir.clone()).unwrap_or_else(|| metadata.target_directory.join("tmt-workspace"))
}

/// The work directory `given` in the settings of a member, where it is not the one for
/// all members, in which each has a directory of its name.
fn own_work_dir<'a>(options: &Options, given: Option<&'a Path>) -> Option<&'a Path> {
    given.filter(|given| options.work_dir.as_deref() != Some(given))
}

/// The work directory of a run of one package.
fn package_work_dir(options: &Options, metadata: &Metadata) -> PathBuf {
    (options.work_dir.clone()).unwrap_or_else(|| metadata.target_directory.join("tmt"))
}

/// The checkpoints that a run with `options` keeps in its work directories, as the run
/// chooses them: nothing is made, and no link is followed. `members` are the packages
/// named for a workspace run (none for all of them), `None` for a run of one package.
/// `kept_by` says of a member whether it keeps a checkpoint, and the work directory of its
/// settings.
pub fn checkpoints_in_work_dirs(
    options: &Options,
    members: Option<&[String]>,
    mut kept_by: impl FnMut(&str) -> (bool, Option<PathBuf>),
) -> Result<Vec<PathBuf>> {
    let metadata = || cargo_metadata(&options.dir.canonicalize()?, &options.cargo);
    let directories = match members {
        None if !options.checkpoint => vec![],
        // Cargo is asked only for what the settings do not say.
        None if options.work_dir.is_some() => options.work_dir.iter().cloned().collect(),
        None => vec![package_work_dir(options, &metadata()?)],
        Some(names) => {
            let metadata = metadata()?;
            let base = workspace_work_dir(options, &metadata);
            (selected_members(&metadata, names)?.iter())
                .filter_map(|name| {
                    let (kept, given) = kept_by(name);
                    let own = own_work_dir(options, given.as_deref());
                    kept.then(|| own.map_or_else(|| base.join(name), Path::to_path_buf))
                })
                .collect()
        }
    };
    Ok((directories.iter())
        .map(|directory| directory.join(CHECKPOINT_FILE))
        .collect())
}

/// Emit each completed package before starting the next one, resolving per-package options
/// via `options_for_package`.
pub fn run_packages_each_with(
    options: &Options,
    names: &[String],
    mut options_for_package: impl FnMut(&str, &Options) -> Result<Options>,
    mut completed: impl FnMut(String, Result<Report>) -> Result<()>,
) -> Result<()> {
    let dir = options
        .dir
        .canonicalize()
        .with_context(|| format!("no such directory: {}", options.dir.display()))?;
    ensure_package_dir(&options.dir, &dir, true)?;
    let metadata = cargo_metadata(&dir, &options.cargo)?;
    let selected = selected_members(&metadata, names)?;
    if !options.lines.is_empty() {
        let selected_pkgs: Vec<&Package> = metadata
            .packages
            .iter()
            .filter(|p| selected.contains(&p.name))
            .collect();
        validate_workspace_lines(&options.lines, &metadata.workspace_root, &selected_pkgs)?;
    }
    let base = workspace_work_dir(options, &metadata);
    fs::create_dir_all(&base).with_context(|| format!("creating {}", base.display()))?;
    let base = base.canonicalize()?;
    let workspace_canon = metadata.workspace_root.canonicalize()?;
    if workspace_canon.starts_with(&base) {
        bail!(
            "the work directory {} contains the workspace",
            base.display()
        );
    }
    let mut member_options = Vec::with_capacity(selected.len());
    let mut used_work_dirs: Vec<(String, PathBuf)> = Vec::new();
    for name in selected {
        let mut member = options_for_package(&name, options)?;
        member.package = Some(name.clone());
        let member_work = if let Some(custom) = own_work_dir(options, member.work_dir.as_deref()) {
            fs::create_dir_all(custom).with_context(|| format!("creating {}", custom.display()))?;
            let canon = custom.canonicalize()?;
            if workspace_canon.starts_with(&canon) {
                bail!(
                    "the work directory {} for `{name}` contains the workspace",
                    canon.display()
                );
            }
            canon
        } else {
            base.join(&name)
        };
        for (other_name, other_dir) in &used_work_dirs {
            if member_work == *other_dir
                || member_work.starts_with(other_dir)
                || other_dir.starts_with(&member_work)
            {
                bail!(
                    "overlapping work directories for `{name}` ({}) and `{other_name}` ({})",
                    member_work.display(),
                    other_dir.display()
                );
            }
        }
        used_work_dirs.push((name.clone(), member_work.clone()));
        member.work_dir = Some(member_work);
        member_options.push((name, member));
    }
    let uniform_copy_settings = member_options
        .first()
        .map(|(_, first)| {
            member_options.iter().all(|(_, m)| {
                m.all_files == first.all_files
                    && m.git_index == first.git_index
                    && m.copy_fixtures == first.copy_fixtures
                    && m.copy_fixture_excludes == first.copy_fixture_excludes
                    && m.stage_external == first.stage_external
            })
        })
        .unwrap_or(true);
    let catalogue_dir = base.join(".catalogue");
    let catalogue = if uniform_copy_settings && (options.list || options.shard.is_some()) {
        for (name, member_dir) in &used_work_dirs {
            if *member_dir == catalogue_dir
                || member_dir.starts_with(&catalogue_dir)
                || catalogue_dir.starts_with(member_dir)
            {
                bail!(
                    "work directory {} for `{name}` overlaps shared workspace catalogue {}",
                    member_dir.display(),
                    catalogue_dir.display()
                );
            }
        }
        let path = work_directory(&base, ".catalogue")?;
        Some(CatalogueSnapshot {
            _lock: WorkLock::take(&path)?,
            path,
            ready: std::cell::Cell::new(false),
        })
    } else {
        None
    };
    let shared_target = if member_options.len() > 1 && !options.list {
        let target = base.join(".shared-target");
        if used_work_dirs
            .iter()
            .any(|(_, dir)| dir.starts_with(&target) || target.starts_with(dir))
        {
            bail!("member work directory overlaps {}", target.display());
        }
        Some(work_directory(&base, ".shared-target")?)
    } else {
        None
    };
    let target_lock = shared_target
        .as_deref()
        .map(WorkLock::take)
        .transpose()?
        .map(Arc::new);
    if let Some(dir) = &shared_target {
        clear_scratch(&dir.join("tmp"))?;
    }
    let shared_target = shared_target
        .map(|dir| work_directory(&dir, "target"))
        .transpose()?;
    let batch = WorkspaceBatch {
        shared_target,
        target_lock,
        metadata: &metadata,
        work: &base,
        catalogue,
        speed_hint_shown: Default::default(),
    };
    let Some(shard) = options.shard else {
        for (name, member) in member_options {
            if crate::interrupt::is_interrupted() {
                return Ok(());
            }
            let result = run_package(&member, Some(&batch), None);
            if let Err(err) = &result
                && crate::interrupt::is_interrupted_err(err)
            {
                return Err(crate::interrupt::Interrupted.into());
            }
            let interrupted = result.as_ref().is_ok_and(|report| report.interrupted);
            completed(name, result)?;
            if interrupted || crate::interrupt::is_interrupted() {
                return Ok(());
            }
        }
        return Ok(());
    };
    if shard.index >= shard.count || member_options.iter().any(|(_, m)| !m.source_only) {
        bail!("shards require --source-only and a valid shard index");
    }
    // A shard needs the counts of preceding members. For an executing batch
    // retain counts only: the entire catalogue need not stay in memory.
    let mut catalogues = Vec::with_capacity(member_options.len());
    for (name, member) in member_options {
        if crate::interrupt::is_interrupted() {
            return Err(crate::interrupt::Interrupted.into());
        }
        let mut preview = member.clone();
        preview.list = true;
        preview.shard = None;
        preview.progress = false;
        let catalogue = run_package(&preview, Some(&batch), None).map(|mut report| {
            let count = report.mutants.as_ref().map_or(0, Vec::len);
            if !member.list {
                report.mutants = None;
            }
            (count, report)
        });
        if catalogue
            .as_ref()
            .is_ok_and(|(_, report)| report.interrupted)
            || crate::interrupt::is_interrupted()
        {
            return Err(crate::interrupt::Interrupted.into());
        }
        catalogues.push((name, member, catalogue));
    }
    let total = catalogues
        .iter()
        .filter_map(|(_, _, catalogue)| catalogue.as_ref().ok())
        .map(|(count, _)| count)
        .sum();
    let mut offset = 0;
    for (name, member, catalogue) in catalogues {
        if crate::interrupt::is_interrupted() {
            return Ok(());
        }
        let result = catalogue.and_then(|(member_total, mut report)| {
            let range = WorkspaceShard {
                offset,
                total,
                member_total,
            };
            offset += member_total;
            if member.list {
                report.analysis.shard = Some(shard);
                let mut index = range.offset;
                if let Some(mutants) = report.mutants.as_mut() {
                    mutants.retain(|_| {
                        let keep = shard.contains(index, total);
                        index += 1;
                        keep
                    });
                }
                Ok(report)
            } else {
                run_package(&member, Some(&batch), Some(range))
            }
        });
        let interrupted = result.as_ref().is_ok_and(|report| report.interrupted);
        completed(name, result)?;
        if interrupted || crate::interrupt::is_interrupted() {
            return Ok(());
        }
    }
    Ok(())
}

/// Says at the end of a package, however it ends, what its runs left behind.
struct LeftoverNote(bool);

impl Drop for LeftoverNote {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        let stopped = leftovers::STOPPED.swap(0, Ordering::Relaxed);
        let not_stopped = leftovers::NOT_STOPPED.swap(0, Ordering::Relaxed);
        if let Some(text) = leftover_note(stopped, not_stopped)
            && self.0
        {
            eprintln!("tmt: {text}");
        }
    }
}

fn leftover_note(stopped: usize, not_stopped: usize) -> Option<String> {
    let stopped = (stopped > 0).then(|| {
        format!("stopped {stopped} processes that the tests had left running after their run")
    });
    let not_stopped = (not_stopped > 0).then(|| {
        format!(
            "after {not_stopped} runs something the tests started may still be running \
             (it could not be found or stopped)"
        )
    });
    match (stopped, not_stopped) {
        (None, None) => None,
        (Some(one), None) | (None, Some(one)) => Some(one),
        (Some(stopped), Some(not_stopped)) => Some(format!("{stopped}; {not_stopped}")),
    }
}

pub fn run(options: &Options) -> Result<Report> {
    run_package(options, None, None)
}

fn capabilities_for(options: &Options) -> report::Capabilities {
    let active_probes = !options.source_only && !options.list;
    report::Capabilities {
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        test_tool: if options.nextest.is_some() {
            "nextest".to_string()
        } else {
            "cargo".to_string()
        },
        operand_recording: active_probes,
        threshold_synthesis: active_probes,
        reachability: active_probes,
    }
}

fn interrupted_stub_report(options: &Options, package: Option<String>) -> Report {
    let mut report = Report {
        capabilities: capabilities_for(options),
        package: package
            .or_else(|| options.package.clone())
            .unwrap_or_default(),
        interrupted: true,
        wrapper_grace_outcomes: options
            .test_selection
            .wrapper
            .as_ref()
            .map(|_| report::WrapperGraceOutcomes::default()),
        ..Report::default()
    };
    if crate::interrupt::is_interrupted() {
        report.interrupted = true;
    }
    report.record_evaluation();
    report
}

fn run_package(
    options: &Options,
    batch: Option<&WorkspaceBatch<'_>>,
    workspace_shard: Option<WorkspaceShard>,
) -> Result<Report> {
    let mut resolved_package: Option<String> = options.package.clone();
    match run_package_inner(options, batch, workspace_shard, &mut resolved_package) {
        Ok(report) => Ok(report),
        Err(err)
            if crate::interrupt::is_interrupted() || crate::interrupt::is_interrupted_err(&err) =>
        {
            Ok(interrupted_stub_report(options, resolved_package))
        }
        Err(err) => Err(err),
    }
}

fn run_package_inner(
    options: &Options,
    batch: Option<&WorkspaceBatch<'_>>,
    workspace_shard: Option<WorkspaceShard>,
    resolved_package: &mut Option<String>,
) -> Result<Report> {
    let mut clock = StageClock::start();
    let _leftovers = LeftoverNote(options.progress);
    let error_values = validate_package_options(options)?;
    let selection = &options.test_selection;
    let note = |text: &str| {
        if options.progress {
            eprintln!("tmt: {}", report::sanitize_inline(text));
        }
    };
    let dir = options
        .dir
        .canonicalize()
        .with_context(|| format!("no such directory: {}", options.dir.display()))?;
    ensure_package_dir(&options.dir, &dir, false)?;

    let local_metadata;
    let metadata = if let Some(batch) = batch {
        batch.metadata
    } else {
        local_metadata = cargo_metadata(&dir, &options.cargo)?;
        &local_metadata
    };
    let catalogue = batch
        .and_then(|batch| batch.catalogue.as_ref())
        .filter(|_| options.list);
    let enclosing_package = metadata
        .packages
        .iter()
        .filter(|p| {
            p.manifest_path
                .parent()
                .is_some_and(|root| dir != root && dir.starts_with(root))
        })
        .max_by_key(|p| {
            p.manifest_path
                .parent()
                .map_or(0, |root| root.as_os_str().len())
        });
    let package = match &options.package {
        Some(name) => find_package(&metadata.packages, name),
        None => metadata
            .packages
            .iter()
            .find(|p| p.manifest_path.parent() == Some(dir.as_path()))
            .or(match &metadata.packages[..] {
                [only] => Some(only),
                _ => None,
            }),
    }
    .ok_or_else(|| {
        if let Some(name) = &options.package {
            anyhow!(no_such_package(&metadata.packages, name))
        } else if let Some(owner) = enclosing_package {
            anyhow!(
                "`{}` is a subdirectory of package `{}` (no Cargo.toml); pass `--package {}` from the workspace/package root (and `--lines <path-relative-to-package-or-workspace>` to narrow files)",
                crate::report::sanitize_inline(&options.dir.display().to_string()),
                crate::report::sanitize_inline(&owner.name),
                crate::report::sanitize_inline(&owner.name),
            )
        } else {
            anyhow!(
                "cannot tell which package to analyse; pass `--package <name>` for one of the workspace's packages ({}), or `--workspace` for all of them",
                crate::report::sanitize_inline(&listed(
                    metadata.packages.iter().map(|p| p.name.as_str())
                ))
            )
        }
    })?;
    *resolved_package = Some(package.name.clone());
    if options.package.is_none()
        && !dir.join("Cargo.toml").is_file()
        && package.manifest_path.parent() != Some(dir.as_path())
        && options.progress
    {
        eprintln!(
            "tmt: note: `{}` has no Cargo.toml; analysing package `{}` (use `--lines <file>` to scope to specific files)",
            crate::report::sanitize_inline(&options.dir.display().to_string()),
            crate::report::sanitize_inline(&package.name),
        );
    }
    // The packages whose tests are built and run: the analysed one, and on request others
    // of the workspace that use it.
    let mut test_packages: Vec<&Package> = vec![package];
    for name in &options.also_test {
        let other = find_package(&metadata.packages, name)
            .ok_or_else(|| anyhow!("--also-test: {}", no_such_package(&metadata.packages, name)))?;
        if !test_packages.iter().any(|p| p.name == other.name) {
            test_packages.push(other);
        }
    }
    if options.test_workspace {
        test_packages.extend(
            metadata
                .packages
                .iter()
                .filter(|other| {
                    !test_packages
                        .iter()
                        .any(|selected| selected.name == other.name)
                })
                .collect::<Vec<_>>(),
        );
    }
    if options.dependents {
        for name in dependents_of(&package.name, &metadata.packages) {
            if let Some(other) = metadata.packages.iter().find(|p| p.name == name)
                && !test_packages.iter().any(|p| p.name == other.name)
            {
                test_packages.push(other);
            }
        }
    }
    let is_kind = |t: &Target, kinds: &[&str]| t.kind.iter().any(|k| kinds.contains(&k.as_str()));
    let root_target = package
        .targets
        .iter()
        .find(|t| {
            is_kind(
                t,
                &["lib", "rlib", "cdylib", "staticlib", "dylib", "proc-macro"],
            )
        })
        .or_else(|| package.targets.iter().find(|t| is_kind(t, &["bin"])))
        .ok_or_else(|| NothingToRun {
            reason: NothingToRunReason::NoLibOrBin,
            message: format!("package `{}` has no lib or bin target", package.name),
        })?;
    if !options.list
        && let Err(err) = validate_target_selection(&test_packages, selection)
    {
        // A name that matches nothing is a slip in a package with tests. In one without
        // any it is not what is wrong.
        let testless = !test_packages
            .iter()
            .any(|p| p.targets.iter().any(|target| target.test));
        return Err(if testless && !options.doc {
            NothingToRun {
                reason: NothingToRunReason::NoTestBinaries,
                message: no_test_binaries(
                    package,
                    &metadata.packages,
                    options.doc,
                    options.dependents || options.test_workspace,
                ),
            }
            .into()
        } else {
            err
        });
    }

    let package_orig_dir = package
        .manifest_path
        .parent()
        .expect("manifest has a parent");
    // What changed since the revision: asked of git once for the whole process, here
    // when the first package starts, of the files as they are just before they are
    // copied (formal/tla/SinceDiff.tla).
    let since = match options.since.as_deref() {
        Some(revision) => Some(SinceChanges::pinned(&metadata.workspace_root, revision)?),
        None => None,
    };
    let lines_scope = requested_scope(
        options,
        &metadata.workspace_root,
        package_orig_dir,
        &package.name,
        batch.is_some(),
    )?;

    // 2. Copy the workspace.
    let PreparedWorkCopy {
        workspace,
        work,
        work_lock,
        copy,
        state,
        external_deps,
    } = prepare_work_copy(options, metadata, batch, catalogue, &note)?;

    // Opened now: that another run is using it, or that it is some other file, is said
    // before anything is built.
    let named_checkpoint = match &options.checkpoint_file {
        Some(path) if options.checkpoint && !options.list => Some(Checkpoint::open_named(path)?),
        _ => None,
    };

    let in_copy = |path: &Path| -> Result<PathBuf> {
        let canonical = path.canonicalize()?;
        let relative = canonical
            .strip_prefix(&workspace)
            .with_context(|| format!("{} is outside the workspace", path.display()))?;
        Ok(copy.join(relative))
    };
    let package_dir = in_copy(
        package
            .manifest_path
            .parent()
            .expect("manifest has a parent"),
    )?;
    let root_file = in_copy(&root_target.src_path)?;
    let source_dir = root_file
        .parent()
        .expect("source file has a parent")
        .to_path_buf();

    // 3. Walk all production roots. Other Cargo targets can include a production
    // module by path, so record them as consumers when deciding what can be probed.
    let mut roots = BTreeMap::new();
    let virtual_workspace = !metadata
        .packages
        .iter()
        .any(|p| p.manifest_path.parent() == Some(workspace.as_path()));
    let enabled_features =
        package.enabled_local_features_in_workspace(&workspace, &options.cargo, virtual_workspace);
    fn incompatible_attr(meta: &syn::Meta) -> bool {
        let path = meta.path();
        if path.is_ident("cfg_attr") {
            return meta
                .require_list()
                .and_then(|list| {
                    list.parse_args_with(
                        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                    )
                })
                .map_or(true, |args| args.iter().skip(1).any(incompatible_attr));
        }
        path.is_ident("no_std") || path.is_ident("no_main") || path.is_ident("no_core")
    }
    let mut bin_roots = BTreeMap::new();
    let mut seen_roots = HashSet::new();
    for owner in &metadata.packages {
        let manifest_dir = owner
            .manifest_path
            .parent()
            .and_then(|dir| in_copy(dir).ok());
        for target in &owner.targets {
            let production = owner.manifest_path == package.manifest_path && target.is_production();
            if let Ok(path) = in_copy(&target.src_path)
                && path.is_file()
            {
                if !seen_roots.insert(path.clone()) {
                    bin_roots.remove(&path);
                } else if production
                    && path != root_file
                    && is_kind(target, &["bin"])
                    && target
                        .required_features
                        .iter()
                        .all(|feature| enabled_features.contains(feature.as_str()))
                    && let Some(source) = state.original(&path, &workspace)?
                    && syn::parse_file(&source).is_ok_and(|file| {
                        !file.attrs.iter().any(|attr| incompatible_attr(&attr.meta))
                    })
                {
                    bin_roots.insert(path.clone(), &target.edition);
                }
                // A root shared by packages is a root of each, with its own
                // `CARGO_MANIFEST_DIR`.
                let selected = roots.entry((path, manifest_dir.clone())).or_insert(false);
                *selected |= production;
            }
        }
    }
    let paths = source_graph_of_targets(
        roots
            .into_iter()
            .map(|((root, manifest_dir), production)| (root, production, manifest_dir)),
        &copy,
        |path| state.original(path, &workspace),
    )?;
    // A bin root included by another target cannot host a private runtime.
    bin_roots.retain(|path, _| {
        paths
            .get(path)
            .is_some_and(|owners| owners.consumers.len() == 1 && owners.consumers.contains(path))
    });
    let analysed_graph: HashSet<PathBuf> = paths.keys().cloned().collect();
    let unresolved_production_include = paths
        .values()
        .any(|owners| owners.unresolved_production_include);
    // A file of the package (or analysed with it) whose copy is not the text the changes
    // were taken of, because it was edited after they were taken (while the run was
    // starting, or while an earlier package of the run went on): its hunks are not used
    // on it, none of its lines is a changed one, and the report says so.
    // What the package's own targets lead to, tests included: a test of the package kept
    // outside its directory (`#[path]` into a shared directory) is checked like one inside
    // it, and a submodule it reaches is the package's.
    let package_graph: HashSet<PathBuf> = if since.is_some() {
        let package_manifest_dir = package
            .manifest_path
            .parent()
            .and_then(|dir| in_copy(dir).ok());
        source_graph_with_non_test(
            package
                .targets
                .iter()
                .filter_map(|target| in_copy(&target.src_path).ok())
                .filter(|path| path.is_file())
                .map(|root| (root, false, true, package_manifest_dir.clone())),
            &copy,
            |path| path.is_file(),
            |path| state.original(path, &workspace),
        )?
        .into_iter()
        // Rust files only: what `include_str!` reads is data, and its changes are not
        // hunks of the diff of Rust files.
        .filter(|(path, owners)| {
            !owners.raw_included && path.extension().is_some_and(|ext| ext == "rs")
        })
        .map(|(path, _)| path)
        .collect()
    } else {
        HashSet::new()
    };
    let mut since_misfits = match &since {
        Some(since) => since.misfits(
            SinceChanges::package_rust_files(&copy, &package_dir)
                .into_iter()
                .chain(
                    analysed_graph
                        .iter()
                        .chain(&package_graph)
                        .filter_map(|path| {
                            let relative = path.strip_prefix(&copy).ok()?;
                            Some(relative.to_string_lossy().with_separators())
                        }),
                ),
            |file| state.copied(&copy.join(file), &workspace),
            &|file| {
                let path = copy.join(file);
                analysed_graph.contains(&path) || package_graph.contains(&path)
            },
        )?,
        None => BTreeSet::new(),
    };
    let scope = match &since {
        Some(since) => {
            let mut scope = lines_scope.unwrap_or_default();
            scope.merge(since.scope(&since_misfits));
            Some(scope)
        }
        None => lines_scope,
    };
    let mut since_hunks = match &since {
        Some(since) if !options.list && options.shard.is_none() => since.hunks.clone(),
        _ => vec![],
    };
    since_hunks.retain(|hunk| !since_misfits.contains(&hunk.file));
    let mut curr_test_only_copy_files: HashSet<PathBuf> = HashSet::new();
    let mut rev_test_only_copy_files: HashSet<PathBuf> = HashSet::new();
    let mut raw_included_copy_files: HashSet<PathBuf> = HashSet::new();
    let mut pure_test_only_copy_files: HashSet<PathBuf> = HashSet::new();
    let mut integration_test_copy_files: HashSet<PathBuf> = HashSet::new();
    let mut earlier_test_modules: Vec<(PathBuf, Option<String>, Option<String>)> = Vec::new();
    let mut earlier_test_modules_valid = true;
    let mut external_unit_tests_changed = false;
    let mut changed_test_fns_possible = true;
    let mut changed_test_fns: BTreeSet<String> = BTreeSet::new();
    let mut curr_ws_graph_has_unresolvable = false;
    let mut rev_diff_info: Option<(PathBuf, BTreeMap<String, char>, BTreeSet<String>)> = None;

    if let Some(since) = &since
        && !options.list
        && options.shard.is_none()
    {
        let (git_top, diff_statuses, untracked_git_rels) = (
            since.git_top.clone(),
            since.statuses.clone(),
            since.untracked.clone(),
        );
        let mut curr_ws_roots: BTreeMap<(PathBuf, Option<PathBuf>), (bool, bool)> = BTreeMap::new();
        for owner in &metadata.packages {
            let pkg_copy_dir = owner.manifest_path.parent().and_then(|d| in_copy(d).ok());
            for target in &owner.targets {
                let prod = owner.name == package.name && target.is_production();
                let non_test = !target.kind.iter().all(|k| k == "test");
                if let Ok(path) = in_copy(&target.src_path)
                    && path.is_file()
                {
                    let entry = curr_ws_roots
                        .entry((path, pkg_copy_dir.clone()))
                        .or_insert((false, false));
                    entry.0 |= prod;
                    entry.1 |= non_test;
                }
            }
        }
        let curr_integration_roots: HashSet<PathBuf> = test_packages
            .iter()
            .flat_map(|pkg| &pkg.targets)
            .filter(|t| t.is_integration_test())
            .filter_map(|t| in_copy(&t.src_path).ok())
            .collect();
        let curr_ws_graph = source_graph_with_non_test(
            curr_ws_roots
                .iter()
                .map(|((p, mdir), (prod, non_test))| (p.clone(), *prod, *non_test, mdir.clone())),
            &copy,
            |p| p.is_file(),
            |path| state.original(path, &workspace),
        )?;

        let rev_blob_cache: RefCell<BTreeMap<PathBuf, Option<String>>> =
            RefCell::new(BTreeMap::new());
        let git_rel_of_copy = |copy_path: &Path| -> Option<String> {
            let ws_rel = copy_path.strip_prefix(&copy).ok()?;
            let full = workspace.join(ws_rel);
            let git_rel = full.strip_prefix(&git_top).ok()?;
            Some(git_rel.to_string_lossy().with_separators())
        };
        let rev_original = |copy_path: &Path| -> Result<Option<String>> {
            if let Some(cached) = rev_blob_cache.borrow().get(copy_path) {
                return Ok(cached.clone());
            }
            let Some(git_rel) = git_rel_of_copy(copy_path) else {
                return Ok(None);
            };
            let val = match diff_statuses.get(&git_rel).copied() {
                Some('A') => None,
                Some(_) => since.text_at_revision(&git_rel)?,
                None if untracked_git_rels.contains(&git_rel) => None,
                None => {
                    if copy_path.is_file() {
                        state.original(copy_path, &workspace)?
                    } else {
                        None
                    }
                }
            };
            rev_blob_cache
                .borrow_mut()
                .insert(copy_path.to_path_buf(), val.clone());
            Ok(val)
        };
        let rev_exists = |copy_path: &Path| -> bool {
            let Some(git_rel) = git_rel_of_copy(copy_path) else {
                return false;
            };
            match diff_statuses.get(&git_rel).copied() {
                Some('A') => false,
                Some(_) => rev_original(copy_path).ok().flatten().is_some(),
                None if untracked_git_rels.contains(&git_rel) => false,
                None => copy_path.is_file(),
            }
        };

        // A root shared by packages is a root of each, with its own `CARGO_MANIFEST_DIR`,
        // at the revision as now.
        let mut rev_ws_roots: BTreeMap<(PathBuf, Option<PathBuf>), (bool, bool)> = BTreeMap::new();
        let mut rev_integration_roots: HashSet<PathBuf> = HashSet::new();
        for owner in &metadata.packages {
            let pkg_copy_dir = owner.manifest_path.parent().and_then(|d| in_copy(d).ok());
            let is_test_pkg = test_packages.iter().any(|tp| tp.name == owner.name);
            for target in &owner.targets {
                let prod = owner.name == package.name && target.is_production();
                let non_test = !target.kind.iter().all(|k| k == "test");
                if let Ok(path) = in_copy(&target.src_path)
                    && rev_exists(&path)
                {
                    let entry = rev_ws_roots
                        .entry((path.clone(), pkg_copy_dir.clone()))
                        .or_insert((false, false));
                    entry.0 |= prod;
                    entry.1 |= non_test;
                    if is_test_pkg && target.is_integration_test() {
                        rev_integration_roots.insert(path);
                    }
                }
            }
            // Inspect `<REV>`'s `Cargo.toml` for explicit `[[test]]` / `[lib]` / `[[bin]]` /
            // `[[example]]` / `[[bench]]` targets and `package.autotests`.
            let manifest_git_rel = owner.manifest_path.canonicalize().ok().and_then(|m| {
                m.strip_prefix(&git_top)
                    .ok()
                    .map(|p| p.to_string_lossy().with_separators())
            });
            let rev_manifest_text = match manifest_git_rel.as_deref() {
                Some(rel) if diff_statuses.contains_key(rel) => since.text_at_revision(rel)?,
                Some(rel) if !untracked_git_rels.contains(rel) => {
                    fs::read_to_string(&owner.manifest_path).ok()
                }
                _ => None,
            };
            let mut rev_autotests = true;
            if let Some(copy_pkg_dir) = &pkg_copy_dir
                && let Some(manifest_str) = &rev_manifest_text
                && let Ok(doc) = manifest_str.parse::<toml_edit::DocumentMut>()
            {
                rev_autotests = doc
                    .get("package")
                    .and_then(|p| p.get("autotests"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if let Some(lib_path) = doc
                    .get("lib")
                    .and_then(|l| l.get("path"))
                    .and_then(|v| v.as_str())
                {
                    let p = normalize(&copy_pkg_dir.join(lib_path));
                    if rev_exists(&p) {
                        let entry = rev_ws_roots
                            .entry((p, Some(copy_pkg_dir.clone())))
                            .or_insert((false, false));
                        entry.0 |= owner.name == package.name;
                        entry.1 = true;
                    }
                }
                for (section, prod_eligible, non_test_flag, default_subdir) in [
                    ("bin", owner.name == package.name, true, "src/bin"),
                    ("example", false, true, "examples"),
                    ("bench", false, true, "benches"),
                    ("test", false, false, "tests"),
                ] {
                    if let Some(tables) = doc.get(section).and_then(|t| t.as_array_of_tables()) {
                        for tbl in tables {
                            let candidates: Vec<PathBuf> = if let Some(explicit) =
                                tbl.get("path").and_then(|v| v.as_str())
                            {
                                vec![normalize(&copy_pkg_dir.join(explicit))]
                            } else if let Some(name) = tbl.get("name").and_then(|v| v.as_str()) {
                                vec![
                                    normalize(
                                        &copy_pkg_dir
                                            .join(default_subdir)
                                            .join(format!("{name}.rs")),
                                    ),
                                    normalize(
                                        &copy_pkg_dir
                                            .join(default_subdir)
                                            .join(name)
                                            .join("main.rs"),
                                    ),
                                ]
                            } else {
                                vec![]
                            };
                            if let Some(found) = candidates.into_iter().find(|p| rev_exists(p)) {
                                let entry = rev_ws_roots
                                    .entry((found.clone(), Some(copy_pkg_dir.clone())))
                                    .or_insert((false, false));
                                entry.0 |= prod_eligible;
                                entry.1 |= non_test_flag;
                                if section == "test" && is_test_pkg {
                                    rev_integration_roots.insert(found);
                                }
                            }
                        }
                    }
                }
            }
            if rev_autotests && let Some(copy_pkg_dir) = &pkg_copy_dir {
                let copy_tests_dir = copy_pkg_dir.join("tests");
                for (git_rel, &st) in &diff_statuses {
                    if st != 'D' || !git_rel.ends_with(".rs") {
                        continue;
                    }
                    let full = git_top.join(git_rel);
                    let Ok(ws_rel) = full.strip_prefix(&workspace) else {
                        continue;
                    };
                    let copy_path = normalize(&copy.join(ws_rel));
                    let Ok(under_tests) = copy_path.strip_prefix(&copy_tests_dir) else {
                        continue;
                    };
                    let comps: Vec<_> = under_tests.components().collect();
                    let is_autodiscovered_it = comps.len() == 1
                        || (comps.len() == 2
                            && copy_path.file_name().is_some_and(|n| n == "main.rs"));
                    if is_autodiscovered_it && rev_exists(&copy_path) {
                        rev_ws_roots
                            .entry((copy_path.clone(), Some(copy_pkg_dir.clone())))
                            .or_insert((false, false));
                        if is_test_pkg {
                            rev_integration_roots.insert(copy_path);
                        }
                    }
                }
            }
        }
        let rev_ws_graph = source_graph_with_non_test(
            rev_ws_roots
                .iter()
                .map(|((p, mdir), (prod, non_test))| (p.clone(), *prod, *non_test, mdir.clone())),
            &copy,
            rev_exists,
            rev_original,
        )?;

        let any_unresolvable_non_test_include = curr_ws_graph
            .values()
            .any(|o| o.unresolvable_non_test_include);
        curr_ws_graph_has_unresolvable = any_unresolvable_non_test_include;

        for (path, owners) in &curr_ws_graph {
            if owners.raw_included {
                raw_included_copy_files.insert(path.clone());
            }
            let rel_str = path
                .strip_prefix(&copy)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned();
            let of_file: Vec<scope::Hunk> = since_hunks
                .iter()
                .filter(|h| h.file == rel_str)
                .cloned()
                .collect();
            if owners.non_test.is_empty() {
                if !any_unresolvable_non_test_include {
                    curr_test_only_copy_files.insert(path.clone());
                }
                if owners
                    .consumers
                    .iter()
                    .any(|c| curr_integration_roots.contains(c))
                {
                    integration_test_copy_files.insert(path.clone());
                }
            } else {
                if !any_unresolvable_non_test_include
                    && !owners.raw_included
                    && !of_file.is_empty()
                    && let Some(orig) = state.original(path, &workspace)?
                    && reverts::changes(&orig, &of_file).is_empty()
                    && reverts::mixed(&orig, &of_file) == 0
                {
                    pure_test_only_copy_files.insert(path.clone());
                }
                // Non-instrumented production modules (e.g. `#[mutants::skip] mod generated;`)
                // are not in `files` (`owners.production.is_empty()`), so restore their inline
                // `#[cfg(test)]` hunks alongside external test submodules when safe!
                if !any_unresolvable_non_test_include
                    && !owners.raw_included
                    && owners.production.is_empty()
                    && owners.consumers.contains(&root_file)
                    && !of_file.is_empty()
                    && let Some(orig) = state.original(path, &workspace)?
                {
                    let of_tests = reverts::test_hunks(&orig, &of_file);
                    if !of_tests.is_empty() {
                        let mut places: Vec<((usize, usize), &str)> = of_tests
                            .iter()
                            .map(|hunk| (scope::range_of(&orig, hunk), hunk.old.as_str()))
                            .collect();
                        places.sort_by_key(|((from, _), _)| std::cmp::Reverse(*from));
                        let mut restored = orig.clone();
                        let mut ok = true;
                        for ((from, to), old) in places {
                            if from > to || to > restored.len() {
                                ok = false;
                                break;
                            }
                            restored.replace_range(from..to, old);
                        }
                        let ok = ok && instrument::parse_source(&restored).is_ok();
                        external_unit_tests_changed = true;
                        if let Some(fns) =
                            crate::weakened_scope::changed_test_fn_suffixes(&orig, &of_tests)
                        {
                            changed_test_fns.extend(fns);
                        } else {
                            changed_test_fns_possible = false;
                        }
                        if ok {
                            earlier_test_modules.push((path.clone(), Some(orig), Some(restored)));
                        } else {
                            earlier_test_modules_valid = false;
                        }
                    }
                }
            }
        }
        for (path, owners) in &rev_ws_graph {
            if owners.non_test.is_empty() {
                if !any_unresolvable_non_test_include {
                    rev_test_only_copy_files.insert(path.clone());
                }
                if owners
                    .consumers
                    .iter()
                    .any(|c| rev_integration_roots.contains(c))
                {
                    integration_test_copy_files.insert(path.clone());
                }
            }
        }

        // Collect all external `#[cfg(test)]` modules of `root_file` (current or `<REV>`)
        // that are not referenced by current non-test production code.
        let mut candidate_unit_test_mods: BTreeSet<PathBuf> = BTreeSet::new();
        if !any_unresolvable_non_test_include {
            for (path, owners) in &curr_ws_graph {
                if owners.non_test.is_empty() && owners.consumers.contains(&root_file) {
                    candidate_unit_test_mods.insert(path.clone());
                }
            }
            for (path, owners) in &rev_ws_graph {
                let used_by_curr_non_test = curr_ws_graph
                    .get(path)
                    .is_some_and(|co| !co.non_test.is_empty());
                if !used_by_curr_non_test
                    && owners.non_test.is_empty()
                    && owners.consumers.contains(&root_file)
                {
                    candidate_unit_test_mods.insert(path.clone());
                }
            }
        }
        for path in candidate_unit_test_mods {
            let curr_text = if path.is_file() {
                state.original(&path, &workspace)?
            } else {
                None
            };
            let rev_text = rev_original(&path)?;
            if curr_text != rev_text {
                let rel_str = path
                    .strip_prefix(&copy)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned();
                // Not the text the changes were taken of (named as not evaluated): the
                // tests as they were cannot be put together from it.
                if since_misfits.contains(&rel_str.with_separators()) {
                    earlier_test_modules_valid = false;
                    continue;
                }
                let of_file: Vec<scope::Hunk> = since_hunks
                    .iter()
                    .filter(|h| h.file == rel_str)
                    .cloned()
                    .collect();
                let meaningful_change = match (&curr_text, &rev_text) {
                    (Some(curr), Some(_)) if !of_file.is_empty() => {
                        instrument::parse_source(curr).is_err()
                            || !reverts::changes(curr, &of_file).is_empty()
                            || !reverts::test_hunks(curr, &of_file).is_empty()
                            || reverts::mixed(curr, &of_file) > 0
                    }
                    _ => true,
                };
                if meaningful_change {
                    external_unit_tests_changed = true;
                    if let (Some(curr), Some(_)) = (&curr_text, &rev_text)
                        && !of_file.is_empty()
                        && let Some(fns) =
                            crate::weakened_scope::changed_test_fn_suffixes(curr, &of_file)
                    {
                        changed_test_fns.extend(fns);
                    } else {
                        changed_test_fns_possible = false;
                    }
                }
                earlier_test_modules.push((path, curr_text, rev_text));
            }
        }
        rev_diff_info = Some((git_top, diff_statuses, untracked_git_rels));
    }

    let mut skipped = vec![];
    let mut files = vec![];
    let mut excluded_any = false;
    let mut next_id = 0u32;
    let want_witnesses = (options.list || options.rebuild || options.source_only)
        && root_target.test_build_arg() == Some(("--lib", None));
    let count_rebuild_witnesses =
        !want_witnesses && root_target.test_build_arg() == Some(("--lib", None));
    let mut witness_candidates = vec![];
    let mut unbuilt_witness_candidates = vec![];
    // What the source says of operands that cannot change, by file and range.
    let mut fixed_operands: BTreeMap<PathBuf, HashMap<(usize, usize), Fixed>> = BTreeMap::new();
    let mut not_constant: BTreeSet<String> = BTreeSet::new();
    // The files that are not looked at otherwise, for the names they define.
    let mut left_out: Vec<String> = vec![];
    for (path, owners) in paths {
        let Some(original) = state.original(&path, &workspace)? else {
            continue; // left by an earlier run; gone or rewritten before the build
        };
        let display = relative_source(&path, &package_dir).display().to_string();
        if scope::matches_any_exclude(
            &options.exclude_files,
            &display,
            Some(&package_dir),
            Some(&copy),
        ) {
            excluded_any = true;
            left_out.push(original);
            continue;
        }
        let selected_file = scope.as_ref().is_none_or(|scope| {
            let relative = path.strip_prefix(&copy).unwrap_or(&path).to_string_lossy();
            scope.touches(&relative, 1, usize::MAX)
        });
        let keep_for_external_unit_tests =
            external_unit_tests_changed && owners.production.contains(&root_file);
        if !selected_file && path != root_file && !keep_for_external_unit_tests {
            left_out.push(original);
            continue;
        }
        match instrument::parse_source(&original) {
            Ok(parsed) => {
                let mut found =
                    instrument::discover_parsed(&original, &parsed, next_id, &error_values);
                // A test can be put into a file that the library alone builds.
                if (want_witnesses || count_rebuild_witnesses)
                    && selected_file
                    && owners.consumers.len() == 1
                    && owners.consumers.contains(&root_file)
                {
                    let discovered = witness::discover_parsed(
                        &original,
                        &parsed,
                        want_witnesses && !options.list,
                    )
                    .into_iter()
                    .map(|mut candidate| {
                        candidate.file = path.clone();
                        candidate
                    });
                    if want_witnesses {
                        witness_candidates.extend(discovered);
                    } else {
                        unbuilt_witness_candidates.extend(discovered);
                    }
                    // With `--literal-operators` the mutant that was built is not the
                    // one these candidates write.
                    if want_witnesses && !options.list && !options.literal_operators {
                        witness_candidates.extend(
                            // Also for what is mutated by building it only (the
                            // product of two literals).
                            stronger_assertions(
                                &original,
                                &parsed,
                                found.sites.iter().chain(&found.rebuild_sites),
                            )
                            .into_iter()
                            .map(|mut candidate| {
                                candidate.file = path.clone();
                                candidate
                            }),
                        );
                    }
                }
                next_id += found.sites.len() as u32;
                fixed_operands.insert(path.clone(), std::mem::take(&mut found.fixed));
                not_constant.append(&mut found.not_constant);
                if owners.consumers.len() != 1
                    || !owners
                        .consumers
                        .iter()
                        .any(|root| root == &root_file || bin_roots.contains_key(root))
                {
                    found.rebuild_sites.append(&mut found.sites);
                }
                let places = if options.list {
                    vec![]
                } else {
                    found
                        .sites
                        .iter()
                        .chain(&found.rebuild_sites)
                        .map(|site| SitePlace::of(report::location("", site)))
                        .collect()
                };
                files.push(SourceFile {
                    display,
                    path,
                    owners: owners.production,
                    compiled_by: owners.consumers,
                    lines: scope::LineIndex::new(&original),
                    original,
                    places,
                    sites: found.sites,
                    rebuild_sites: found.rebuild_sites,
                    rendered: None,
                });
            }
            Err(err) => {
                if selected_file {
                    let diagnostic = format!("{err:#}");
                    note(&format!("skipping {display}: {diagnostic}"));
                    let end_line = scope::line_of(&original, original.len());
                    let end_column = original.rsplit('\n').next().unwrap_or("").chars().count() + 1;
                    skipped.push(report::SkippedSite::new(
                        report::Location {
                            file: display,
                            line: 1,
                            column: 1,
                            ..Default::default()
                        },
                        (end_line, end_column),
                        report::SkipReason::UnparseableSource,
                        Some(diagnostic),
                    ));
                }
            }
        }
    }

    let names_matter = (fixed_operands.values().flat_map(HashMap::values))
        .any(|fixed| matches!(fixed, Fixed::Bits | Fixed::Sizes));
    if names_matter {
        for original in &left_out {
            if let Ok(parsed) = instrument::parse_source(original) {
                not_constant.append(&mut instrument::not_constant(&parsed));
            }
        }
    }

    // Where the tests of a file changed and nothing else says so, the whole program of
    // the file is looked at: what they found out before and let through now is theirs.
    let mut tests_changed: Vec<(PathBuf, Vec<scope::Hunk>)> = vec![];
    let mut saw_skipped_test_hunks = false;
    // Files with a change that is tried undone: they are looked at even with no site.
    let mut undo_paths: HashSet<PathBuf> = HashSet::new();
    let undoes_changes = options.rules.allows(&[crate::rules::PR_REVERT]);
    let mut not_built_reverts: usize = 0;
    // Changed files that have nothing else to look at; only kept to tell whether the build
    // compiles them.
    let mut only_changed: Vec<SourceFile> = vec![];
    let mut changed_paths: HashSet<PathBuf> = HashSet::new();
    let mut beyond_places: HashSet<(PathBuf, usize, usize)> = HashSet::new();
    // Only the requested lines, if any were requested.
    if let Some(scope) = &scope {
        for file in &mut files {
            let relative = file
                .path
                .strip_prefix(&copy)
                .unwrap_or(&file.path)
                .to_string_lossy()
                .into_owned();
            let in_scope = |site: &Site| {
                scope.touches(&relative, file.lines.line_of(site.start), file.lines.line_of(site.end))
                    // A function is in scope by its signature line too.
                    || scope.touches(&relative, site.line, site.line)
            };
            let mut of_file: Vec<scope::Hunk> = since_hunks
                .iter()
                .filter(|hunk| hunk.file == relative.with_separators())
                .cloned()
                .collect();
            // The text that the changes are undone in is this one: it has to be the one
            // the hunks are of. (Checked when the copy was made; should it not fit now,
            // nothing of the file is used, for its lines in the scope are not the
            // changed ones either.)
            let misfit = !scope::fits(&file.original, &of_file);
            if misfit {
                since_misfits.insert(relative.with_separators());
                of_file.clear();
            }
            let changes_count = reverts::changes(&file.original, &of_file).len();
            let mixed_count = reverts::mixed(&file.original, &of_file);
            if !raw_included_copy_files.contains(&file.path)
                && !curr_ws_graph_has_unresolvable
                && !of_file.is_empty()
                && changes_count == 0
                && mixed_count == 0
            {
                pure_test_only_copy_files.insert(file.path.clone());
            }
            if !undoes_changes {
                // Not asked for.
            } else if options.rebuild || options.source_only {
                if changes_count > 0 || mixed_count > 0 {
                    undo_paths.insert(file.path.clone());
                }
            } else {
                not_built_reverts += changes_count;
                if changes_count > 0 {
                    changed_paths.insert(file.path.clone());
                }
            }
            let of_tests = reverts::test_hunks(&file.original, &of_file);
            let file_tests_changed = !of_tests.is_empty()
                || (external_unit_tests_changed && file.owners.contains(&root_file));
            if !file_tests_changed {
                file.sites.retain(in_scope);
            } else if !options.weakened_tests.is_enabled() || options.source_only {
                if file
                    .sites
                    .iter()
                    .chain(&file.rebuild_sites)
                    .any(|site| !in_scope(site))
                {
                    saw_skipped_test_hunks = true;
                }
                file.sites.retain(in_scope);
            } else {
                beyond_places.extend(
                    file.sites
                        .iter()
                        .filter(|site| !in_scope(site) && options.rules.may_select(site))
                        .map(|site| (file.path.clone(), site.start, site.end)),
                );
                if !of_tests.is_empty() {
                    if let Some(fns) =
                        crate::weakened_scope::changed_test_fn_suffixes(&file.original, &of_tests)
                    {
                        changed_test_fns.extend(fns);
                    } else {
                        changed_test_fns_possible = false;
                    }
                    tests_changed.push((file.path.clone(), of_tests));
                }
            }
            file.rebuild_sites.retain(in_scope);
            if misfit {
                file.sites.clear();
                file.rebuild_sites.clear();
            }
        }
        let (kept, dropped): (Vec<_>, Vec<_>) = files.into_iter().partition(|f| {
            !f.sites.is_empty()
                || !f.rebuild_sites.is_empty()
                || f.path == root_file
                || witness_candidates.iter().any(|c| c.file == f.path)
                || unbuilt_witness_candidates.iter().any(|c| c.file == f.path)
                || undo_paths.contains(&f.path)
                || tests_changed.iter().any(|(p, _)| *p == f.path)
        });
        files = kept;
        only_changed.extend(
            dropped
                .into_iter()
                .filter(|file| changed_paths.contains(&file.path)),
        );
    }
    since_hunks.retain(|hunk| !since_misfits.contains(&hunk.file));
    // Only the rules that were asked for. The probes of the other sites stay in the
    // program where a file is looked at at all: what they see of the operands says which
    // mutants of their neighbours are none (see the planning below).
    if options.rules.is_active() {
        for file in &mut files {
            // What is only built is there for the changes of its source: a site without one
            // that was asked for is no site of this run.
            file.rebuild_sites
                .retain(|site| options.rules.may_select_built(site));
            if options.source_only {
                file.sites
                    .retain(|site| options.rules.may_select_built(site));
            } else if options.list || !file.sites.iter().any(|site| options.rules.may_select(site))
            {
                file.sites.retain(|site| options.rules.may_select(site));
            }
        }
        let selected = |candidate: &witness::Candidate| {
            candidate.existing || options.rules.allows(&[candidate.rule])
        };
        witness_candidates.retain(selected);
        unbuilt_witness_candidates.retain(selected);
    }
    // No change since the revision is passed over in silence: one that nothing above
    // accounts for is named, and counted as not evaluated.
    let mut unevaluated_changes: Vec<UnevaluatedChange> = vec![];
    if let Some(since) = &since {
        let mut workspace_files: Option<HashSet<PathBuf>> = None;
        let excluded_in_copy = |path: &Path| {
            scope::matches_any_exclude(
                &options.exclude_files,
                &relative_source(path, &package_dir).display().to_string(),
                Some(&package_dir),
                Some(&copy),
            )
        };
        let reached: Vec<PathBuf> = analysed_graph
            .iter()
            .chain(&package_graph)
            .filter_map(|path| Some(workspace.join(path.strip_prefix(&copy).ok()?)))
            .collect();
        let members: Vec<PathBuf> = metadata
            .packages
            .iter()
            .filter(|owner| owner.name != package.name)
            .filter_map(|owner| owner.manifest_path.parent()?.canonicalize().ok())
            .collect();
        unevaluated_changes = unattributed_changes(
            since,
            package_orig_dir,
            &members,
            &reached,
            unresolved_production_include,
            &|full| in_copy(full).is_ok_and(|path| excluded_in_copy(&path)),
            &|full| in_copy(full).is_ok_and(|path| analysed_graph.contains(&path)),
            &mut |full| {
                if workspace_files.is_none() {
                    workspace_files = Some(workspace_source_files(
                        metadata,
                        &package.name,
                        &in_copy,
                        &copy,
                        |path| state.original(path, &workspace),
                    )?);
                }
                Ok(in_copy(full).is_ok_and(|path| {
                    workspace_files
                        .as_ref()
                        .is_some_and(|files| files.contains(&path))
                }))
            },
        )?;
        // A file the user excluded is not asked about; one that is named already is not
        // named twice.
        let misfits: Vec<UnevaluatedChange> = since_misfits
            .iter()
            .filter(|file| !excluded_in_copy(&copy.join(file)))
            .filter(|file| !unevaluated_changes.iter().any(|named| named.path == **file))
            .map(|file| UnevaluatedChange {
                path: file.clone(),
                why: "edited after the run read what changed since the revision: the copy is \
                      not the text those changes are of, so they are neither analysed nor \
                      tried undone; run again"
                    .to_string(),
            })
            .collect();
        unevaluated_changes.extend(misfits);
    }
    // The one list that is named and counted: a file is in it once, however many of the
    // detectors above found it.
    let unevaluated_changes = distinct_changes(unevaluated_changes);
    for change in &unevaluated_changes {
        let display = relative_source(&copy.join(&change.path), &package_dir)
            .display()
            .to_string();
        note(&format!("not evaluated: {display}: {}", change.why));
        skipped.push(report::SkippedSite::new(
            report::Location {
                file: display,
                line: 1,
                column: 1,
                ..Default::default()
            },
            (1, 1),
            report::SkipReason::ChangeNotEvaluated,
            Some(change.why.clone()),
        ));
    }
    if !options.list {
        for candidate in witness_candidates.iter().filter(|c| !c.existing) {
            if let Some(file) = files.iter_mut().find(|file| file.path == candidate.file) {
                let at = witness_location(file, candidate);
                file.places.push(SitePlace::of(at));
            }
        }
    }
    let witness_in_scope = |candidate: &witness::Candidate| {
        let Some(file) = files.iter().find(|file| file.path == candidate.file) else {
            return false;
        };
        let relative = file
            .path
            .strip_prefix(&copy)
            .unwrap_or(&file.path)
            .to_string_lossy();
        scope.as_ref().is_none_or(|scope| {
            let site_in_scope = if candidate.edits.len() == 1 {
                scope.touches(&relative, *candidate.scope.start(), *candidate.scope.end())
            } else {
                candidate.edits.iter().any(|edit| {
                    scope.touches(
                        &relative,
                        file.lines.line_of(edit.span.start),
                        file.lines.line_of(edit.span.end),
                    )
                })
            };
            site_in_scope
                || candidate
                    .signature_lines
                    .iter()
                    .any(|&line| scope.touches(&relative, line, line))
        })
    };
    witness_candidates.retain(&witness_in_scope);
    unbuilt_witness_candidates.retain(&witness_in_scope);
    let not_built_witnesses = unbuilt_witness_candidates
        .iter()
        .filter(|candidate| !candidate.existing)
        .count();

    let has_production_changes = match &rev_diff_info {
        Some((git_top, diff_statuses, untracked_git_rels))
            if (!tests_changed.is_empty() || external_unit_tests_changed) && !options.list =>
        {
            let mut ignore_dirs: Vec<&Path> = vec![&work, &metadata.target_directory];
            if let Some(b) = batch {
                ignore_dirs.push(b.work);
            }
            let kept = options
                .checkpoint_file
                .as_deref()
                .map(canonical_destination)
                .map(|path| crate::checkpoint::files_of(&path))
                .unwrap_or_default();
            ignore_dirs.extend(kept.iter().map(PathBuf::as_path));
            has_non_test_changes_since(
                &workspace,
                &copy,
                &ignore_dirs,
                git_top,
                diff_statuses,
                untracked_git_rels,
                &pure_test_only_copy_files,
                &curr_test_only_copy_files,
                &rev_test_only_copy_files,
            )?
        }
        _ => true,
    };
    let unassessed_test_changes: Vec<String> = if let Some(since) = &since
        && !options.list
        && options.shard.is_none()
    {
        since
            .changed_files()
            .into_iter()
            .filter(|f| integration_test_copy_files.contains(&normalize(&copy.join(f))))
            .collect()
    } else {
        vec![]
    };
    let total_sites: usize = files
        .iter()
        .map(|f| {
            f.sites
                .iter()
                .filter(|site| options.rules.may_select(site))
                .count()
                + f.rebuild_sites.len()
        })
        .sum::<usize>()
        + witness_candidates
            .iter()
            .filter(|candidate| !candidate.existing)
            .count();
    let files_with_sites = files
        .iter()
        .filter(|f| {
            !f.sites.is_empty()
                || !f.rebuild_sites.is_empty()
                || witness_candidates
                    .iter()
                    .any(|c| !c.existing && c.file == f.path)
        })
        .count();
    note(&format!(
        "{total_sites} sites in {files_with_sites} {}",
        if files_with_sites == 1 {
            "file"
        } else {
            "files"
        }
    ));
    if options.source_only {
        for file in &mut files {
            file.rebuild_sites.append(&mut file.sites);
        }
    }

    let alloc_path = state
        .original(&root_file, &workspace)?
        .and_then(|text| instrument::alloc_path(&instrument::parse_source(&text).ok()?));
    let source_mutants = |file: &SourceFile, site: &Site, include_boundary: bool| {
        let mut mutants = instrument::source_mutants_in(site, alloc_path.as_deref());
        if include_boundary {
            mutants.extend(instrument::source_boundary_mutant(site));
        }
        mutants.retain(|mutant| {
            !options.rules.is_active()
                || (options.rules).allows(&crate::rules::rules_of_source(site, mutant))
        });
        if options.literal_operators {
            instrument::literal_operator_mutants(&file.original, site, &mut mutants);
        }
        instrument::keep_line_ends(&file.original, &mut mutants);
        mutants
    };
    let counts = options.shard.map(|_| {
        let regular: usize = files
            .iter()
            .map(|file| {
                file.rebuild_sites
                    .iter()
                    .map(|site| source_mutants(file, site, true).len())
                    .sum::<usize>()
            })
            .sum();
        let total = regular
            + witness_candidates
                .iter()
                .filter(|candidate| !candidate.existing)
                .count();
        (regular, total)
    });
    if let (Some(range), Some((_, local_total))) = (workspace_shard, counts)
        && range.member_total != local_total
    {
        bail!("package catalogue changed while preparing its workspace shard");
    }
    let in_shard = |index| match (options.shard, counts, workspace_shard) {
        (Some(shard), _, Some(range)) => shard.contains(range.offset + index, range.total),
        (Some(shard), Some((_, total)), _) => shard.contains(index, total),
        _ => true,
    };
    if let Some((mut index, _)) = counts {
        witness_candidates.retain(|candidate| {
            if candidate.existing {
                return true;
            }
            let selected = in_shard(index);
            index += 1;
            selected
        });
    }
    let empty_shard = counts.is_some_and(|(_, total)| !(0..total).any(in_shard));

    let package_path = package.manifest_path.parent().unwrap_or(Path::new("."));
    let mut report_path = repository_prefix(package_path);
    if report_path.is_empty()
        && batch.is_some()
        && let Ok(relative) = package_path.strip_prefix(&workspace)
    {
        report_path = workspace_report_prefix(relative);
    }
    let mut report = Report {
        capabilities: capabilities_for(options),
        package: package.name.clone(),
        sites: if empty_shard { 0 } else { total_sites },
        analysis: report::Analysis {
            package_path: report_path,
            since: options.since.clone(),
            no_weakened_tests: !options.weakened_tests.is_enabled(),
            weakened_tests_mode: (options.weakened_tests
                != crate::weakened_scope::WeakenedTestsMode::Auto)
                .then_some(options.weakened_tests.as_str()),
            max_weakened_mutants: options.max_weakened_mutants,
            lines: options.lines.clone(),
            exclude_files: options.exclude_files.clone(),
            rules: options.rules.included(),
            exclude_rules: options.rules.excluded(),
            tests_of: test_packages.iter().map(|p| p.name.clone()).collect(),
            cargo: options.cargo.clone(),
            opt_level: options.opt_level,
            timeout_seconds: options.timeout_seconds,
            baseline_timeout_seconds: options.baseline_timeout_seconds,
            baseline_jobs: (options.baseline_jobs > 1).then_some(options.baseline_jobs),
            timeout_recheck: if options.serial_timeout_rechecks {
                "serial"
            } else {
                "none"
            },
            wrapper_grace_seconds: selection
                .wrapper
                .as_ref()
                .map(|_| options.wrapper_grace.as_secs()),
            rebuild: options.rebuild || options.source_only,
            verified: options.verify && !options.source_only,
            doc_tests: options.doc,
            source_only: options.source_only,
            literal_operators: options.literal_operators,
            shard: options.shard,
            nextest: options.nextest.clone(),
            error_values: error_values
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
            test_selection: None,
            custom_harnesses: vec![],
            git_index: options.git_index,
            copy_fixtures: options.copy_fixtures.clone(),
            copy_fixture_excludes: options.copy_fixture_excludes.clone(),
            output_fixtures: options.output_fixtures.clone(),
            stage_external: options.stage_external.clone(),
            checkpoint: (options.checkpoint && !options.list).then(|| {
                options
                    .checkpoint_file
                    .clone()
                    .unwrap_or_else(|| work.join(CHECKPOINT_FILE))
            }),
        },
        skipped,
        wrapper_grace_outcomes: if options.list {
            None
        } else {
            selection
                .wrapper
                .as_ref()
                .map(|_| report::WrapperGraceOutcomes::default())
        },
        baseline: if options.list {
            None
        } else {
            options.baseline.clone()
        },
        unassessed_test_changes,
        weakened_checks: (!options.list && saw_skipped_test_hunks).then(|| {
            report::WeakenedChecks {
                skipped_reason: Some(if !options.weakened_tests.is_enabled() {
                    report::WeakenedSkipReason::Disabled
                } else {
                    report::WeakenedSkipReason::SourceOnly
                }),
                ..report::WeakenedChecks::default()
            }
        }),
        ..Report::default()
    };
    if options.list {
        if catalogue.is_none() {
            state.settle(&workspace)?;
        }
        let mut candidates = vec![];
        let mut index = 0;
        for file in &files {
            let sites = file
                .sites
                .iter()
                .map(|site| (site, false))
                .chain(file.rebuild_sites.iter().map(|site| (site, true)));
            for (site, requires_rebuild) in sites {
                for mutant in source_mutants(file, site, true) {
                    if in_shard(index) {
                        candidates.push(report::Candidate {
                            rule: crate::rules::rules_of_source(site, &mutant)[0],
                            what: mutant.what,
                            into: mutant.into,
                            requires_rebuild,
                            edits: vec![candidate_edit(
                                file,
                                mutant.start,
                                mutant.end,
                                mutant.replacement,
                            )],
                        });
                    }
                    index += 1;
                }
            }
        }
        candidates.extend(
            witness_candidates
                .iter()
                .filter(|candidate| !candidate.existing)
                .filter_map(|candidate| {
                    let file = files.iter().find(|file| file.path == candidate.file)?;
                    Some(report::Candidate {
                        rule: candidate.rule,
                        what: "witness".into(),
                        into: candidate.description.clone(),
                        requires_rebuild: true,
                        edits: candidate
                            .edits
                            .iter()
                            .map(|edit| {
                                candidate_edit(
                                    file,
                                    edit.span.start,
                                    edit.span.end,
                                    edit.replacement.clone(),
                                )
                            })
                            .collect(),
                    })
                }),
        );
        report.mutants = Some(candidates);
        return Ok(report);
    }
    let ws_package_prefix = package_dir
        .strip_prefix(&copy)
        .unwrap_or(Path::new(""))
        .to_string_lossy()
        .with_separators();
    let all_files_excluded = excluded_any && files.is_empty();
    let is_partial_scope = scope.is_some()
        || !options.exclude_files.is_empty()
        || options.shard.is_some()
        || options.rules.is_active();
    if empty_shard
        || ((scope.is_some() || all_files_excluded || options.rules.is_active())
            && total_sites == 0
            && undo_paths.is_empty())
    {
        // Restore files changed by a previous run before reporting a selection with no work.
        state.settle(&workspace)?;
        if let Some(path) = &options.baseline {
            let loaded = crate::baseline::load(path)?;
            loaded.validate_for_package(&package.name, path)?;
        }
        if crate::interrupt::is_interrupted() {
            report.interrupted = true;
        }
        if !report.interrupted
            && let Some(path) = &options.write_baseline
        {
            let partial = crate::baseline::PartialScope {
                scope: scope.as_ref(),
                exclude_files: &options.exclude_files,
                exclude_base_dir: Some(&package_dir),
                exclude_allowed_root: Some(&copy),
                preserve_all_existing: true,
            };
            let target = crate::baseline::WriteTarget {
                single_package: batch.is_none().then_some(package.name.as_str()),
                sole_member: metadata.packages.len() == 1,
            };
            let written = crate::baseline::write_scoped_for(
                path,
                &package.name,
                &ws_package_prefix,
                &[],
                Some(&partial),
                target,
            );
            // A signal while the baseline waited for its lock: the report is still given,
            // only the baseline is left as it was.
            let summary = match written {
                Err(err) if crate::interrupt::is_interrupted_err(&err) => {
                    report.interrupted = true;
                    crate::baseline::WriteSummary::default()
                }
                written => written?,
            };
            if summary.preserved > 0 {
                note(&format!(
                    "baseline {}: preserved {} out-of-scope entries (no sites evaluated)",
                    path.display(),
                    summary.preserved
                ));
            }
        }
        if !empty_shard {
            report.mutants_not_built += not_built_reverts + not_built_witnesses;
        }
        report.mutants_not_evaluated += unevaluated_changes.len();
        if crate::interrupt::is_interrupted() {
            report.interrupted = true;
        }
        report.record_evaluation();
        if let Some(path) = report.analysis.checkpoint.as_deref() {
            let checkpoint = named_checkpoint.map_or_else(|| Checkpoint::open(path), Ok)?;
            let settings = serde_json::json!({
                "analysis": crate::campaign_identity::settings_of(&report.analysis)?,
                "package": &package.name
            });
            let identity = crate::campaign_identity::compute(&copy, &settings, [], false)?;
            checkpoint.start(&identity.digest, identity.recorded(path, settings))?;
            checkpoint.finish()?;
        }
        return Ok(report);
    }

    // No test binary can come of the build: said without building anything.
    let runs_doc_tests = options.doc
        && test_packages
            .iter()
            .any(|p| p.targets.iter().any(|target| target.doctest));
    if !runs_doc_tests && builds_no_tests(&test_packages, selection) {
        state.settle(&workspace)?;
        return Err(NothingToRun {
            reason: NothingToRunReason::NoTestBinaries,
            message: no_test_binaries(
                package,
                &metadata.packages,
                options.doc,
                options.dependents || options.test_workspace,
            ),
        }
        .into());
    }

    // The injected runtime indexes its per-thread arrays by probe ID. Number the
    // retained probes together so a narrow scope does not allocate slots for omitted sites.
    for (id, site) in files
        .iter_mut()
        .flat_map(|file| &mut file.sites)
        .enumerate()
    {
        site.id = id as u32;
    }
    // The sites outside of what changed, looked at for the sake of the tests that did.
    let beyond: HashSet<u32> = files
        .iter()
        .flat_map(|file| {
            file.sites
                .iter()
                .filter(|site| beyond_places.contains(&(file.path.clone(), site.start, site.end)))
                .map(|site| site.id)
        })
        .collect();

    let root_source = state
        .original(&root_file, &workspace)?
        .with_context(|| format!("{} is missing", root_target.src_path.display()))?;
    // Keep generated modules below Cargo's auto-discovered bin files.
    let runtime_dir = source_dir.join(RUNTIME_MOD);
    let mut bin_suffixes = BTreeMap::new();
    let mut pending_roots = Vec::new();
    let mut runtimes = HashSet::new();
    for (root, edition) in bin_roots
        .into_iter()
        .chain(std::iter::once((root_file.clone(), &root_target.edition)))
    {
        if options.source_only
            || !files
                .iter()
                .any(|file| !file.sites.is_empty() && file.compiled_by.contains(&root))
        {
            continue;
        }
        let original = if root == root_file {
            root_source.clone()
        } else {
            state
                .original(&root, &workspace)?
                .with_context(|| format!("missing bin root {}", root.display()))?
        };
        let runtime = runtime_dir.join(format!("{RUNTIME_MOD}_{edition}.rs"));
        if runtimes.insert(edition) {
            state.write_creating_dirs(&runtime, &instrument::runtime_source(edition))?;
        }
        let path = relative_source(&runtime, root.parent().context("missing bin directory")?);
        let alias = format!("extern crate std as {STD_ALIAS};");
        let mut suffix = if original.contains(&alias) {
            String::new()
        } else {
            format!("\n#[doc(hidden)]\n{alias}\n")
        };
        suffix.push_str(&format!(
            "\n#[doc(hidden)]\n#[path = {path:?}]\nmod {RUNTIME_MOD};\n"
        ));
        if root != root_file && !files.iter().any(|file| file.path == root) {
            pending_roots.push((root.clone(), format!("{original}{suffix}")));
        }
        bin_suffixes.insert(root, suffix);
    }
    let root_suffix = bin_suffixes.remove(&root_file).unwrap_or_default();
    let bin_suffix = |file: &SourceFile| bin_suffixes.get(&file.path).map_or("", String::as_str);
    let suffix_for = |file: &SourceFile| {
        if file.path == root_file {
            root_suffix.as_str()
        } else {
            bin_suffix(file)
        }
    };

    // 4. Build, disabling the sites whose probe does not compile (formal/tla/RepairLoop.tla).
    clock.enter(Stage::Build);
    let mut disabled: HashSet<u32> = HashSet::new();
    let mut exact = HashSet::new();
    let mut repairs = BTreeMap::new();
    let build_target = match batch.and_then(|b| b.shared_target.as_ref()) {
        Some(target) => target.clone(),
        None => work_directory(&work, "target")?,
    };
    // Cargo embeds target/tmp in integration tests. Keep it private to the
    // current member even when its dependency artifacts are shared.
    let _member_tmp = if batch.is_some_and(|b| b.shared_target.is_some()) {
        let tmp = build_target.join("tmp");
        clear_scratch(&tmp)?;
        fs::create_dir(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        Some(ScratchDir(tmp))
    } else {
        None
    };
    let target_flags = test_build_flags(
        &test_packages,
        selection,
        &workspace,
        &options.cargo,
        virtual_workspace,
    );
    let build_scope = if target_flags.is_some() {
        report::TestBuildScope::SelectedTargets
    } else {
        report::TestBuildScope::PackageWide
    };
    let build_note = if selection.has_target_filters() && target_flags.is_none() {
        "Cargo is using a package-wide build because the selected test targets cannot be expressed exactly.\n"
    } else {
        ""
    };
    if !build_note.is_empty() {
        note(build_note.trim_end());
    }
    // An observation uses only the library's unit-test artifact. The baseline and
    // source mutants still need the normal library build to check cfg(not(test)).
    let can_build_only_observer = !options.doc
        && target_flags.is_none()
        && test_packages.len() == 1
        && package.targets.len() == 1
        && root_target.test
        && root_target.test_build_arg() == Some(("--lib", None));
    let package_spec = |p: &Package| -> Result<CargoPackageSpec> {
        let dir = in_copy(
            p.manifest_path
                .parent()
                .context("missing manifest directory")?,
        )?;
        Ok(p.cargo_spec(dir.strip_prefix(&copy)?.to_owned()))
    };
    let test_package_specs = test_packages
        .iter()
        .map(|p| package_spec(p))
        .collect::<Result<Vec<_>>>()?;
    // What changed in the working copy since a build compiled it, and how long a build
    // that compiles the crate takes (formal/tla/SourceRebuild.tla).
    let source_disk = OnDisk { copy: &copy };
    let changed_sources = ChangedSources::new(&source_disk).within(&copy);
    let lint_cap = LintCap::for_directory(&copy);
    let repeated = std::cell::Cell::new(Duration::ZERO);
    // What a mutant makes cargo compile again, or may: its package, what depends on it (also
    // between it and the tests of another package), and all whose tests are run.
    let dependents = dependents_of(&package.name, &metadata.packages);
    let repeated_manifests: BTreeSet<PathBuf> = metadata
        .packages
        .iter()
        .filter(|p| dependents.contains(&p.name) || test_packages.iter().any(|t| t.name == p.name))
        .filter_map(|p| Some(comparable_path(&in_copy(&p.manifest_path).ok()?)))
        .collect();
    let member_lock = work_lock;
    let target_lock = batch.and_then(|b| b.target_lock.clone());
    let work_lock = target_lock.clone().or_else(|| member_lock.clone());
    #[derive(Clone, Copy, PartialEq)]
    enum CompileMode {
        Lib,
        Full,
        Check,
        CheckTest,
    }
    let selected = target_flags.as_deref().unwrap_or_default();
    let needs_bins = selected
        .iter()
        .any(|arg| arg.starts_with("--test=") || arg.starts_with("--bench="));
    let harness = |arg: &&String| arg.starts_with("--bin=") || arg.starts_with("--example=");
    let needs_test_profile = selected.iter().any(|arg| harness(&arg));
    // Without integration tests Cargo may omit ordinary bins altogether. It
    // also builds test-enabled examples only as harnesses. Confirm a broader
    // default check's rejection against the exact test build in either case.
    let check_may_be_broader = selected.is_empty()
        && test_packages.iter().any(|pkg| {
            let has_integration = pkg
                .targets
                .iter()
                .any(|t| t.is_integration_test() && t.test && t.required_features.is_empty());
            pkg.targets.iter().any(|t| {
                (t.is_bin() && !has_integration)
                    || (t.test && matches!(t.test_build_arg(), Some(("--example", _))))
            })
        });
    let compile_tests = |work: &Path,
                         copy: &Path,
                         build_target: &Path,
                         lint_cap: &LintCap,
                         mode: CompileMode,
                         jobs: Option<usize>,
                         progress: bool,
                         limit: Option<Duration>,
                         line: &mut dyn FnMut(&str)|
     -> Result<std::process::Output> {
        let mut command = Command::new("cargo");
        isolate_copy_command(&mut command, work);
        for lock in member_lock.iter().chain(target_lock.iter()) {
            lock.retain_for(&mut command);
        }
        if let Some(jobs) = jobs {
            command.env("CARGO_BUILD_JOBS", jobs.to_string());
        }
        match mode {
            CompileMode::Lib => command.args(["test", "--no-run", "--lib"]),
            CompileMode::Full => command.args(["test", "--no-run"]).args(selected),
            CompileMode::Check if selected.is_empty() => {
                command.args(["check", "--tests", "--bins", "--examples"])
            }
            CompileMode::Check => command
                .arg("check")
                .args(selected.iter().filter(|arg| !harness(arg)))
                .args(needs_bins.then_some("--bins")),
            CompileMode::CheckTest => command
                .args(["check", "--profile=test"])
                .args(selected.iter().filter(harness)),
        }
        .arg("--message-format=json")
        .args(package_flags(&test_package_specs, copy))
        .args(options.cargo.flags())
        .current_dir(copy)
        .env("CARGO_TARGET_DIR", build_target)
        .env("CARGO_BUILD_BUILD_DIR", build_target)
        .envs(profile_env_for(options.opt_level, copy));
        lint_cap.apply(&mut command);
        run_cargo_with_progress(&mut command, progress, limit, line)
    };
    let build_test_binaries =
        |observer: bool, limit: Option<Duration>| -> Result<std::process::Output> {
            let started = Instant::now();
            // When the last of what is compiled only once was done: the rest of the build is
            // what a mutant repeats.
            let mut once = Duration::ZERO;
            let progress = options.progress && !observer;
            let output = compile_tests(
                &work,
                &copy,
                &build_target,
                &lint_cap,
                if observer && can_build_only_observer {
                    CompileMode::Lib
                } else {
                    CompileMode::Full
                },
                None,
                progress,
                limit,
                &mut |line| {
                    if progress && compiled_only_once(line, &repeated_manifests) {
                        once = started.elapsed();
                    }
                },
            )?;
            repeated.set(started.elapsed().saturating_sub(once));
            if output.status.success() {
                changed_sources.timed(
                    &String::from_utf8_lossy(&output.stdout),
                    &root_file,
                    started.elapsed(),
                );
            }
            Ok(output)
        };
    let cargo_build = || build_test_binaries(false, None);
    // A build that a verdict is taken from: of the changed source or of nothing, and
    // within a limit (formal/tla/SourceRebuild.tla). Every such build goes through here:
    // mutants, witnesses, changes undone and the tests as they were. A build that was
    // stopped at its limit, or that cargo still answered from an earlier compilation
    // after the retry, is `Failed` and comes to no verdict.
    let build_changed = |observer: bool| -> Result<(SourceBuild, Option<std::process::Output>)> {
        changed_sources.build(!observer, |limit| {
            build_test_binaries(observer, Some(limit))
        })
    };
    // `build_changed(false)` for a change whose refusal is a verdict (a mutant, a change
    // undone, the tests as they were): a refusal that rests only on errors without a code
    // is confirmed with the code without the change (`without_change`) and the change
    // again (`with_change`) before it is taken (`ChangedSources::build_confirming`).
    let confirm = |confirmed: &mut Option<cargo::RefusalKey>,
                   without_change: &mut dyn FnMut() -> Result<()>,
                   with_change: &mut dyn FnMut() -> Result<()>|
     -> Result<(SourceBuild, Option<std::process::Output>)> {
        changed_sources.build_confirming(
            true,
            |limit| build_test_binaries(false, Some(limit)),
            without_change,
            with_change,
            confirmed,
        )
    };
    let build_confirmed = |without_change: &mut dyn FnMut() -> Result<()>,
                           with_change: &mut dyn FnMut() -> Result<()>| {
        confirm(&mut None, without_change, with_change)
    };
    let has_probe_sites = !options.source_only && files.iter().any(|f| !f.sites.is_empty());
    let repair_fingerprint = has_probe_sites.then(|| {
        let test_pkg_names: Vec<&str> = test_packages.iter().map(|p| p.name.as_str()).collect();
        repair_cache::compute_fingerprint(
            &state.root,
            &copy,
            &workspace,
            &state,
            &external_deps,
            &package.name,
            &test_pkg_names,
            &options.cargo,
            options.opt_level,
            target_flags.as_deref(),
            &error_values,
            options.doc,
            &files,
        )
    });
    // Fingerprint uninstrumented roots even when only a child module is selected.
    for (root, text) in pending_roots {
        state.write(&root, &text)?;
    }
    if let Some(fingerprint) = &repair_fingerprint {
        let cached = repair_cache::load(&work, fingerprint);
        if !cached.is_empty() {
            for entry in cached {
                if let Some(file) = files.iter().find(|f| f.display == entry.file)
                    && let Some(site) = file.sites.get(entry.site_index)
                    && site.start == entry.start
                    && site.end == entry.end
                    && site.text == entry.text
                    && format!("{:?}", site.kind) == entry.kind
                {
                    disabled.insert(site.id);
                    if entry.exact {
                        exact.insert(site.id);
                    }
                    repairs.entry(site.id).or_insert(entry.reason);
                }
            }
            if !disabled.is_empty() {
                note(&format!(
                    "reusing {} cached repair exclusion(s)",
                    disabled.len()
                ));
            }
        }
    }
    let mut rounds = 0;
    let mut newly_disabled = HashSet::new();
    let (build, baseline_build, first_rebuild) = loop {
        for file in &mut files {
            let suffix = suffix_for(file);
            write_rendered(file, &state, suffix, &disabled, &newly_disabled)?;
        }
        if !files.iter().any(|f| f.path == root_file) {
            state.write(&root_file, &format!("{root_source}{root_suffix}"))?;
        }
        if rounds == 0 {
            state.settle(&workspace)?;
        }
        note(if rounds == 0 {
            "building the instrumented crate"
        } else {
            "rebuilding without the sites that failed to compile"
        });
        let build_started = Instant::now();
        let output = cargo_build()?;
        let build_elapsed = build_started.elapsed();
        let names: Vec<&str> = test_packages.iter().map(|p| p.name.as_str()).collect();
        let build = parse_build_output(&String::from_utf8_lossy(&output.stdout), &names);
        if output.status.success() {
            if let Some(fingerprint) = &repair_fingerprint {
                let cached_entries: Vec<repair_cache::CachedSite> = files
                    .iter()
                    .flat_map(|file| {
                        file.sites
                            .iter()
                            .enumerate()
                            .filter(|(_, site)| disabled.contains(&site.id))
                            .map(|(site_index, site)| repair_cache::CachedSite {
                                file: file.display.clone(),
                                site_index,
                                start: site.start,
                                end: site.end,
                                text: site.text.clone(),
                                kind: format!("{:?}", site.kind),
                                reason: repairs.get(&site.id).cloned().unwrap_or_default(),
                                exact: exact.contains(&site.id),
                            })
                    })
                    .collect();
                let _ = repair_cache::save(&work, fingerprint, &cached_entries);
            }
            break (build, build_elapsed, repeated.get());
        }
        let diagnostics = || {
            [
                build.diagnostics.join("\n"),
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ]
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n")
        };
        if build.errors.is_empty() {
            bail!("the build failed:\n{build_note}{}", diagnostics());
        }
        if build
            .errors
            .iter()
            .any(|error| is_non_probe_error(error, &files, &copy))
        {
            bail!(
                "the build failed with an error unrelated to instrumentation:\n{build_note}{}",
                diagnostics()
            );
        }
        rounds += 1;
        let before = disabled.len();
        let mut blamed_now: HashSet<u32> = HashSet::new();
        for error in &build.errors {
            let blamed = blame_with_exact(error, &files, &copy, &disabled, &mut exact);
            if std::env::var_os("TMT_DEBUG").is_some() {
                eprintln!(
                    "tmt: debug: blaming {blamed:?} for\n{}",
                    report::sanitize_terminal(&error.rendered)
                );
            }
            for id in blamed {
                repairs
                    .entry(id)
                    .or_insert_with(|| error.rendered.lines().next().unwrap_or("").to_string());
                blamed_now.insert(id);
            }
        }
        disabled.extend(blamed_now.iter().copied());
        newly_disabled = blamed_now;
        if disabled.len() == before || rounds > MAX_REPAIR_ROUNDS {
            bail!(
                "the crate does not build after instrumentation.\n\
                 {build_note}Does `cargo test --no-run` pass on the original for the same targets?\n{}",
                diagnostics()
            );
        }
    };
    let built_sources = {
        // A feature can also be turned on behind cargo's back: by compiler flags (in
        // the environment or a configuration file) and by a build script.
        // Every variable of flags for the compiler: also those of one target
        // (`CARGO_TARGET_<TRIPLE>_RUSTFLAGS`).
        let behind_cargo = features_from_flags(
            std::env::vars_os()
                .filter(|(name, _)| name.to_string_lossy().ends_with("RUSTFLAGS"))
                .map(|(_, value)| Some(value)),
        ) || build.build_scripts.iter().any(|script| {
            script["cfgs"].as_array().is_some_and(|cfgs| {
                cfgs.iter()
                    .any(|cfg| cfg.as_str().is_some_and(|cfg| cfg.contains("feature")))
            })
        }) || configuration_names_a_feature(
            &copy,
            std::env::var_os("CARGO_HOME").map(PathBuf::from),
        );
        // The other settings the compiler has by itself, too.
        let set_by_flags = |names: fn(&str) -> bool| {
            std::env::vars_os()
                .filter(|(name, _)| name.to_string_lossy().ends_with("RUSTFLAGS"))
                .any(|(_, flags)| names(&flags.to_string_lossy()))
                || configured_flags_name(
                    &copy,
                    std::env::var_os("CARGO_HOME").map(PathBuf::from),
                    names,
                )
        };
        let set_by_a_script = |names: fn(&str) -> bool| {
            build
                .build_scripts
                .iter()
                .filter_map(|script| script["cfgs"].as_array())
                .flatten()
                .any(|cfg| cfg.as_str().is_none_or(names))
        };
        let assertions_behind_cargo =
            set_by_flags(names_debug_assertions) || set_by_a_script(names_debug_assertions);
        let target_behind_cargo =
            set_by_flags(adds_target_cfg) || set_by_a_script(TargetCfg::is_named_in);
        let reported = Reported {
            features: !behind_cargo,
            debug_assertions: !assertions_behind_cargo,
            target: (!target_behind_cargo)
                .then(|| target_of_build(&build.artifacts, &build_target, &copy, &work))
                .flatten(),
        };
        BuiltSources::from_artifacts(&build.artifacts, &build.features, &reported, &copy)
    };
    let left_out = LeftOut::of(&built_sources);
    // Ownership follows the target so the next member can retire stale fixtures.
    output_fixture::stage(
        &workspace,
        build_target
            .parent()
            .expect("target is inside a work directory"),
        &build_target,
        &options.output_fixtures,
    )?;
    let checkpoint_path = report.analysis.checkpoint.as_deref();
    let checkpoint = match named_checkpoint {
        Some(checkpoint) => Some(checkpoint),
        None => checkpoint_path.map(Checkpoint::open).transpose()?,
    };
    let doc_packages = test_packages
        .iter()
        .filter(|p| options.doc && p.targets.iter().any(|target| target.doctest));
    if build.test_binaries.is_empty() && doc_packages.clone().next().is_none() {
        let text = no_test_binaries(
            package,
            &metadata.packages,
            options.doc,
            options.dependents || options.test_workspace,
        );
        return Err(NothingToRun {
            reason: NothingToRunReason::NoTestBinaries,
            message: format!("{build_note}{text}"),
        }
        .into());
    }

    // 5. Trace run: what does each test observe?
    clock.enter(Stage::Baseline);
    let mut session = Session {
        rules: options.rules.clone(),
        progress: options.progress,
        serial_timeout_rechecks: options.serial_timeout_rechecks,
        package_dir: package_dir.clone(),
        binaries: vec![],
    };
    let wrapper = selection
        .wrapper
        .as_ref()
        .map(|path| {
            let relative = wrapper_relative(path)?;
            let copied = copy.join(&relative);
            if !copied.is_file() {
                bail!(
                    "test wrapper is missing from the work copy: {}",
                    copied.display()
                );
            }
            Ok(copied)
        })
        .transpose()?;
    let mut runners: Vec<(String, Runner, PathBuf)> = vec![];
    // Of a harness that is not libtest's. It may run its tests for an answer: it has the
    // time their baseline has.
    let baseline_budget = options
        .baseline_timeout_seconds
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_BASELINE_TIMEOUT);
    let ask = |exe: &Path, args: &[&str], cwd: &Path| {
        ask_harness(exe, args, cwd, &work, work_lock.as_deref(), baseline_budget)
    };
    let root_test_exe = |built: &BuildOutput| {
        built
            .test_binaries
            .iter()
            .find(|(name, _, owner, kind)| {
                *name == root_target.name && *owner == package.name && *kind == root_target.kind
            })
            .map(|(_, exe, _, _)| exe.clone())
    };
    let source_lib_exe = root_test_exe(&build);
    let root_exe = (!witness_candidates.is_empty())
        .then(|| source_lib_exe.clone())
        .flatten();
    let mut discovered_tests: Vec<String> = vec![];
    let mut empty_bin_targets: Vec<(String, String)> = vec![];
    if let Some(nextest) = &options.nextest {
        runners.push((
            "nextest".to_owned(),
            Runner::Nextest {
                copy: copy.clone(),
                target_dir: build_target.clone(),
                profile: nextest.profile.clone(),
                opt_level: options.opt_level,
                packages: test_package_specs.clone(),
                flags: options.cargo.flags(),
                lint_cap: lint_cap.clone(),
            },
            session.package_dir.clone(),
        ));
    } else {
        validate_built_targets(&test_packages, selection, &build.test_binaries)?;
        let mut matched_includes: BTreeSet<String> = BTreeSet::new();
        for (name, exe, owner, kind) in build.test_binaries.iter().cloned() {
            if !artifact_target_selected(&name, &kind, selection) {
                continue;
            }
            let owner_package = test_packages
                .iter()
                .find(|p| p.name == owner)
                .expect("binaries are filtered by these packages");
            let cwd = in_copy(
                owner_package
                    .manifest_path
                    .parent()
                    .expect("manifest has a parent"),
            )?;
            let custom = Harnesses::of_manifest(&cwd.join("Cargo.toml")).is_custom(&name, &kind);
            let planned = harness::plan(custom, selection, |args| ask(&exe, args, &cwd))?;
            if planned != harness::Plan::Libtest {
                let full = if selection.enabled() {
                    format!("{owner}::{}::{name}", kind.join("+"))
                } else if owner == package.name {
                    name
                } else {
                    format!("{owner}::{name}")
                };
                if planned == harness::Plan::LeftOut {
                    note(&format!(
                        "`{full}` has a harness of its own (`harness = false`) and does not list and select its tests by name as libtest does; it is not run"
                    ));
                    continue;
                }
                note(&format!(
                    "`{full}` has a harness of its own (`harness = false`); it is run whole and without arguments, as by `cargo test`"
                ));
                report.analysis.custom_harnesses.push(full.clone());
                runners.push((
                    full,
                    Runner::Custom {
                        exe,
                        wrapper: wrapper.clone(),
                    },
                    cwd,
                ));
                continue;
            }
            if selection.enabled() {
                let all = list_tests(
                    &exe,
                    &cwd,
                    &work,
                    false,
                    true,
                    work_lock.as_deref(),
                    baseline_budget,
                )?;
                if all.is_empty() && kind.first().map(String::as_str) == Some("bin") {
                    empty_bin_targets.push((owner.clone(), name.clone()));
                }
                let ignored = list_tests(
                    &exe,
                    &cwd,
                    &work,
                    true,
                    true,
                    work_lock.as_deref(),
                    baseline_budget,
                )?;
                for test in all {
                    let was_ignored = ignored.contains(&test);
                    if (!was_ignored || selection.include_ignored)
                        && !selection.exclude.iter().any(|name| name == &test)
                    {
                        discovered_tests.push(test.clone());
                    }
                    if !selection.matches_test(&test, was_ignored) {
                        continue;
                    }
                    if selection.include.iter().any(|wanted| wanted == &test) {
                        matched_includes.insert(test.clone());
                    }
                    runners.push((
                        format!("{owner}::{}::{name}::{test}", kind.join("+")),
                        Runner::Isolated {
                            exe: exe.clone(),
                            test,
                            ignored: was_ignored,
                            wrapper: wrapper.clone(),
                        },
                        cwd.clone(),
                    ));
                }
                continue;
            }
            // Tests of other packages are named after their package.
            let name = if owner == package.name {
                name
            } else {
                format!("{owner}::{name}")
            };
            runners.push((name, Runner::Exe(exe), cwd));
        }
        if selection.enabled() && !runners.is_empty() && !selection.include.is_empty() {
            let missing: Vec<&str> = selection
                .include
                .iter()
                .filter(|wanted| !matched_includes.contains(wanted.as_str()))
                .map(String::as_str)
                .collect();
            if !missing.is_empty() {
                let hint = no_tests_matched_hint(
                    &test_packages,
                    selection,
                    &empty_bin_targets,
                    &discovered_tests,
                );
                bail!(
                    "{build_note}--include-test matched no test named {}{hint}",
                    missing
                        .iter()
                        .map(|n| report::code_span(n))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
    }
    if selection.enabled() && runners.is_empty() {
        let hint = no_tests_matched_hint(
            &test_packages,
            selection,
            &empty_bin_targets,
            &discovered_tests,
        );
        bail!("{build_note}no tests matched the requested selection{hint}");
    }
    let selected_tests = selection.enabled().then(|| report::TestSelection {
        build_scope,
        wrapper: selection
            .wrapper
            .as_ref()
            .map(|path| path.display().to_string()),
        tests: runners.iter().map(|(name, _, _)| name.clone()).collect(),
    });
    for owner in doc_packages {
        let doc = Runner::Doc {
            copy: copy.clone(),
            target_dir: build_target.clone(),
            package: package_spec(owner)?,
            opt_level: options.opt_level,
            flags: options.cargo.flags(),
            lint_cap: lint_cap.clone(),
        };
        let name = if owner.name == package.name {
            "doc tests".to_owned()
        } else {
            format!("{}::doc tests", owner.name)
        };
        let cwd = in_copy(owner.manifest_path.parent().expect("manifest has a parent"))?;
        runners.push((name, doc, cwd));
    }
    report.analysis.test_selection = selected_tests;
    let baseline_jobs = options.baseline_jobs.clamp(1, runners.len().max(1));
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    let grouped = runners
        .iter()
        .any(|(_, runner, _)| matches!(runner, Runner::Exe(_)));
    let baseline_threads = if grouped {
        // Base the budget on the full catalogue, never the shrinking queue
        // of live candidates. Stop counting once all workers could be used.
        let sharing = if options.source_only
            && baseline_jobs > 1
            && baseline_jobs < source_worker_limit(options.jobs)
        {
            let candidates = files
                .iter()
                .flat_map(|file| {
                    file.rebuild_sites
                        .iter()
                        .flat_map(move |site| source_mutants(file, site, true))
                })
                .take(SOURCE_MUTANTS_PER_WORKER * source_worker_limit(options.jobs))
                .count();
            source_worker_count(candidates, options.jobs)
        } else if options.source_only {
            source_worker_limit(options.jobs)
        } else {
            options.jobs
        };
        baseline_thread_count(cores, baseline_jobs, sharing)
    } else {
        None
    };
    let identity = if checkpoint.is_some() {
        let mut build_inputs: Vec<_> = build
            .build_scripts
            .iter()
            .map(serde_json::Value::to_string)
            .collect();
        build_inputs.sort();
        // An external crate can inherit package metadata from a workspace
        // manifest that has no artifact of its own. Bind rustc's observed
        // compile-time values to each artifact, including absent variables.
        let mut env_inputs = BTreeSet::new();
        for (_, artifacts) in &build.artifacts {
            for artifact in artifacts {
                if let Some(info) = dependency_file(artifact) {
                    for value in info
                        .lines()
                        .filter_map(|line| line.strip_prefix("# env-dep:"))
                    {
                        env_inputs.insert((artifact, value.to_owned()));
                    }
                }
            }
        }
        // Build script outputs and compile-time values can contain secrets. Only their digest enters
        // the checkpoint, never the Cargo event payload.
        let settings = serde_json::json!({
            "build_scripts": build_inputs, "env_inputs": env_inputs,
            "compile_settings": build.compile_settings, "baseline_threads": baseline_threads, "cores": grouped.then_some(cores),
            "analysis": crate::campaign_identity::settings_of(&report.analysis)?,
            "package": &package.name, "jobs": options.jobs,
            "verify": options.verify, "audit": options.audit, "effects": options.effects,
            "all_files": options.all_files, "build_scope": build_scope,
            "runners": runners.iter().map(|(name, runner, cwd)| (name, runner.executable(), cwd)).collect::<Vec<_>>()
        });
        // Cargo injects manifest fields through env! even when rustc lists no
        // manifest among the source dependencies of an external path crate.
        let mut inputs = build.manifests;
        for (root, artifacts) in &build.artifacts {
            inputs.insert(root.clone());
            if let Some(dependencies) = artifacts
                .iter()
                .map(|artifact| artifact_inputs(artifact, root, &copy))
                .find(|deps| !deps.is_empty())
            {
                inputs.extend(dependencies);
            } else {
                // An unfamiliar Cargo output layout cannot hide changed
                // compilation inputs behind a stable artifact name.
                inputs.extend(artifacts.iter().cloned());
            }
        }
        inputs.extend(
            build
                .build_scripts
                .iter()
                .filter_map(|script| script.get("out_dir")?.as_str().map(PathBuf::from)),
        );
        // The snapshot is already included. The paths outside it include
        // dependency sources, generated build inputs, and staged fixtures.
        inputs.retain(|path| !path.starts_with(&copy));
        inputs.extend(
            options
                .output_fixtures
                .iter()
                .map(|fixture| build_target.join(&fixture.to)),
        );
        inputs.extend(
            options
                .stage_external
                .iter()
                .map(|entry| normalize(&copy.join(&entry.rel))),
        );
        Some(crate::campaign_identity::compute(
            &copy,
            &settings,
            inputs,
            options.nextest.is_some(),
        )?)
    } else {
        None
    };
    // The marks by which a run says that it gave up are made where nothing else makes
    // files: the working directory is this analysis's alone while it is locked. A
    // directory shared with others (the temporary one, between containers that count
    // their processes alike) could hand one run's mark to another.
    let marks = marks_dir(&work)?;
    // The files by which the runs' leftovers are found: this user's alone.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&marks, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("making {} private", marks.display()))?;
    }
    if options.progress {
        eprintln!(
            "tmt: baselines: 0/{} completed ({} workers)",
            runners.len(),
            baseline_jobs
        );
    }

    let baseline_stage = if options.source_only {
        "baseline_untraced"
    } else {
        "baseline_trace"
    };
    let diagnostic_path = work.join("baseline-timeout.json");
    let _ = fs::remove_file(&diagnostic_path);
    let completed_baselines = std::sync::atomic::AtomicUsize::new(0);
    let completed_timings = std::sync::Mutex::new(Vec::<report::BaselineTimingEntry>::new());
    let total_baselines = runners.len();
    let wrapper_grace_counter = selection
        .wrapper
        .as_ref()
        .map(|_| Arc::new(runner::WrapperGraceCounter::default()));

    #[derive(Debug)]
    enum BaselinePoolError {
        Timeout(Box<report::BaselineTimeoutDiagnostic>),
        Failed(Box<report::BaselineFailureDiagnostic>),
    }

    impl std::fmt::Display for BaselinePoolError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Timeout(diag) => write!(
                    f,
                    "baseline timeout in stage `{}` for `{}`",
                    diag.stage, diag.runner
                ),
                Self::Failed(diag) => write!(f, "the tests in `{}` {}", diag.runner, diag.reason),
            }
        }
    }

    impl std::error::Error for BaselinePoolError {}

    let disable_proptest_persistence = should_disable_proptest_persistence(
        copy_has_proptest_regressions(&copy),
        std::env::var_os(PROPTEST_DISABLE_ENV).is_some(),
        keep_proptest_persistence_requested(std::env::var_os(TMT_KEEP_PROPTEST_PERSISTENCE_ENV)),
    );

    let baseline_result = progress::track_baselines(options.progress, runners.len(), |progress| {
        run_pool(runners.len(), baseline_jobs, |slot| {
            let index = slot;
            let (name, runner, cwd) = runners[index].clone();
            let result = (|| {
                let trace_path = work.join(format!("trace-{index}.tsv"));
                let _ = fs::remove_file(&trace_path);
                let mut bin = TestBinary {
                    name,
                    cwd,
                    marks: marks.clone(),
                    git_ceiling: work.clone(),
                    work_lock: work_lock.clone(),
                    tests: BTreeSet::new(),
                    runner,
                    baseline: Duration::ZERO,
                    untraced_baseline: None,
                    timeout_diagnostic: std::sync::Once::new(),
                    traced: Duration::ZERO,
                    timeout: options.timeout_seconds.map(Duration::from_secs),
                    wrapper_grace: options.wrapper_grace,
                    wrapper_grace_counter: wrapper_grace_counter.clone(),
                    report_slow: options.progress,
                    disable_proptest_persistence,
                    baseline_threads,
                    filtered_timings: Default::default(),
                    test_times: Default::default(),
                    trace: Trace::default(),
                    effects_baseline: std::sync::OnceLock::new(),
                };
                session.note(&format!("tracing `{}`", bin.name));
                let started = Instant::now();
                let trace_env = trace_path.to_string_lossy().into_owned();
                let trace = [("TMT_TRACE", trace_env.as_str())];
                let isolated_test = match &bin.runner {
                    Runner::Isolated { test, .. } => Some(test.clone()),
                    _ => None,
                };
                match run_baseline(
                    &bin,
                    if options.source_only { &[] } else { &trace },
                    baseline_budget,
                    &work.join(format!("baseline-{index}.log")),
                    false,
                )? {
                    BaselineRun::Passed => {}
                    BaselineRun::TimedOut {
                        elapsed,
                        log,
                        log_summary,
                    } => {
                        let log_path =
                            log.unwrap_or_else(|| work.join(format!("baseline-{index}.log")));
                        let (rerun_args, exclude_args) = match &bin.runner {
                            Runner::Isolated { test, .. } => (
                                vec!["--include-test".to_string(), test.clone()],
                                vec!["--exclude-test".to_string(), test.clone()],
                            ),
                            Runner::Exe(_) | Runner::Custom { .. } => {
                                let target = bin
                                    .name
                                    .rsplit_once("::")
                                    .map_or(bin.name.as_str(), |(_, t)| t)
                                    .to_string();
                                (vec!["--test-target".to_string(), target], vec![])
                            }
                            Runner::Nextest { .. } | Runner::Doc { .. } => (vec![], vec![]),
                        };
                        let completed =
                            completed_baselines.load(std::sync::atomic::Ordering::Acquire);
                        let diagnostic = report::BaselineTimeoutDiagnostic {
                            schema_version: report::SCHEMA_VERSION,
                            package: package.name.clone(),
                            stage: baseline_stage,
                            runner: bin.name.clone(),
                            test: isolated_test,
                            elapsed_seconds: round_millis(elapsed),
                            budget_seconds: baseline_budget.as_secs(),
                            completed_baselines: completed,
                            total_baselines,
                            partial_baseline: true,
                            log: log_path,
                            lines: options.lines.clone(),
                            rerun_args,
                            exclude_args,
                            completed_timings: Vec::new(),
                            log_summary,
                        };
                        return Err(BaselinePoolError::Timeout(Box::new(diagnostic)).into());
                    }
                    BaselineRun::Failed {
                        reason,
                        elapsed,
                        log,
                        log_summary,
                    } => {
                        let completed =
                            completed_baselines.load(std::sync::atomic::Ordering::Acquire);
                        let diagnostic = report::BaselineFailureDiagnostic {
                            schema_version: report::SCHEMA_VERSION,
                            package: package.name.clone(),
                            stage: baseline_stage,
                            runner: bin.name.clone(),
                            test: isolated_test,
                            reason,
                            elapsed_seconds: round_millis(elapsed),
                            completed_baselines: completed,
                            total_baselines,
                            log,
                            completed_timings: Vec::new(),
                            log_summary,
                        };
                        return Err(BaselinePoolError::Failed(Box::new(diagnostic)).into());
                    }
                }
                bin.traced = started.elapsed();
                bin.baseline = bin.traced;
                if options.source_only {
                    bin.untraced_baseline = Some(BaselineTiming::Completed(bin.baseline));
                }
                // Recording slows code in loops down a lot, and the time limit of every mutant
                // is a multiple of this: where it matters, time the tests as the mutants run them.
                if !options.source_only && bin.traced > SLOW_TRACE {
                    let started = Instant::now();
                    match run_baseline(
                        &bin,
                        &[],
                        bin.traced,
                        &work.join(format!("baseline-{index}-untraced.log")),
                        true,
                    )? {
                        BaselineRun::Passed => {
                            let elapsed = started.elapsed();
                            bin.untraced_baseline = Some(BaselineTiming::Completed(elapsed));
                            bin.baseline = elapsed;
                        }
                        BaselineRun::TimedOut { .. } => {
                            bin.untraced_baseline = Some(BaselineTiming::StillRunning(bin.traced));
                        }
                        BaselineRun::Failed {
                            reason,
                            elapsed,
                            log,
                            log_summary,
                        } => {
                            let completed =
                                completed_baselines.load(std::sync::atomic::Ordering::Acquire);
                            let diagnostic = report::BaselineFailureDiagnostic {
                                schema_version: report::SCHEMA_VERSION,
                                package: package.name.clone(),
                                stage: "baseline_untraced",
                                runner: bin.name.clone(),
                                test: isolated_test,
                                reason,
                                elapsed_seconds: round_millis(elapsed),
                                completed_baselines: completed,
                                total_baselines,
                                log,
                                completed_timings: Vec::new(),
                                log_summary,
                            };
                            return Err(BaselinePoolError::Failed(Box::new(diagnostic)).into());
                        }
                    }
                }
                // No file means no probe was reached. Anything else unreadable or malformed means
                // the evidence is incomplete, and conclusions drawn from it would be wrong.
                let make_baseline_failure =
                    |stage: &'static str, reason: &'static str, log: PathBuf, detail: String| {
                        let completed =
                            completed_baselines.load(std::sync::atomic::Ordering::Acquire);
                        BaselinePoolError::Failed(Box::new(report::BaselineFailureDiagnostic {
                            schema_version: report::SCHEMA_VERSION,
                            package: package.name.clone(),
                            stage,
                            runner: bin.name.clone(),
                            test: isolated_test.clone(),
                            reason,
                            elapsed_seconds: round_millis(bin.baseline),
                            completed_baselines: completed,
                            total_baselines,
                            log,
                            completed_timings: Vec::new(),
                            log_summary: vec![detail],
                        }))
                    };
                let text = match fs::read_to_string(&trace_path) {
                    Ok(text) => text,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
                    Err(err) => {
                        return Err(make_baseline_failure(
                            baseline_stage,
                            "failed to read baseline trace",
                            trace_path.clone(),
                            format!("cannot read the trace of `{}`: {err}", bin.name),
                        )
                        .into());
                    }
                };
                bin.trace = Trace::parse(&text);
                // Every record ends with a newline: a last line without one was cut
                // short, even where what is left of it parses (as for a mutant's trace).
                if !text.is_empty() && !text.ends_with('\n') {
                    bin.trace.malformed_lines += 1;
                }
                if bin.trace.malformed_lines > 0 {
                    return Err(make_baseline_failure(
                        baseline_stage,
                        "produced a malformed baseline trace",
                        trace_path.clone(),
                        format!(
                            "the trace of `{}` has {} malformed lines; not drawing conclusions from it",
                            bin.name, bin.trace.malformed_lines
                        ),
                    )
                    .into());
                }
                match &bin.runner {
                    Runner::Exe(exe) => {
                        let list = |ignored: bool| {
                            list_tests(
                                exe,
                                &bin.cwd,
                                &work,
                                ignored,
                                false,
                                work_lock.as_deref(),
                                baseline_budget,
                            )
                        };
                        let (all, ignored) =
                            match list(false).and_then(|all| Ok((all, list(true)?))) {
                                Ok(tests) => tests,
                                Err(err)
                                    if crate::interrupt::is_interrupted()
                                        || crate::interrupt::is_interrupted_err(&err) =>
                                {
                                    return Err(err);
                                }
                                Err(err) => {
                                    return Err(make_baseline_failure(
                                        baseline_stage,
                                        "failed to list baseline tests",
                                        exe.clone(),
                                        format!("{err:#}"),
                                    )
                                    .into());
                                }
                            };
                        bin.tests = all.difference(&ignored).cloned().collect();
                    }
                    Runner::Nextest {
                        copy,
                        target_dir,
                        profile,
                        opt_level,
                        packages,
                        flags,
                        lint_cap,
                    } => {
                        bin.tests = list_nextest_tests(
                            copy,
                            target_dir,
                            profile.as_deref(),
                            *opt_level,
                            &nextest_flags(packages, copy, flags),
                            lint_cap,
                            &work,
                            work_lock.as_deref(),
                        )
                        .unwrap_or_default();
                    }
                    _ => {}
                }
                if let Ok(mut timings) = completed_timings.lock() {
                    timings.push(report::BaselineTimingEntry {
                        runner: bin.name.clone(),
                        test: isolated_test,
                        elapsed_seconds: round_millis(bin.baseline),
                    });
                }
                completed_baselines.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                Ok(bin)
            })();
            progress.complete(if result.is_ok() {
                progress::Outcome::Survived
            } else {
                progress::Outcome::Failed
            });
            result
        })
    });
    let collect_completed_timings = || -> Vec<report::BaselineTimingEntry> {
        let mut timings = completed_timings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        timings.sort_by(|a, b| {
            b.elapsed_seconds
                .total_cmp(&a.elapsed_seconds)
                .then_with(|| a.runner.cmp(&b.runner))
        });
        timings
    };
    session.binaries = match baseline_result {
        Ok(binaries) => binaries,
        Err(err) => match err.downcast::<BaselinePoolError>() {
            Ok(BaselinePoolError::Timeout(mut diagnostic)) => {
                // Record the final completed count and timings after all parallel baseline workers
                // joined so stderr, stdout JSON, and baseline-timeout.json always agree.
                diagnostic.completed_baselines =
                    completed_baselines.load(std::sync::atomic::Ordering::Acquire);
                diagnostic.completed_timings = collect_completed_timings();
                let write_status = serde_json::to_string_pretty(&diagnostic)
                    .map_err(anyhow::Error::from)
                    .and_then(|json| {
                        use std::io::Write as _;
                        static NEXT_DIAG_TMP: std::sync::atomic::AtomicUsize =
                            std::sync::atomic::AtomicUsize::new(0);
                        let seq = NEXT_DIAG_TMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let tmp = work.join(format!(
                            ".baseline-timeout.{}.{seq}.tmp",
                            std::process::id()
                        ));
                        let mut file = fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&tmp)?;
                        if let Err(err) = file
                            .write_all(format!("{json}\n").as_bytes())
                            .and_then(|()| file.flush())
                        {
                            drop(file);
                            let _ = fs::remove_file(&tmp);
                            return Err(err.into());
                        }
                        drop(file);
                        if let Err(rename_err) = fs::rename(&tmp, &diagnostic_path) {
                            let _ = fs::remove_file(&tmp);
                            return Err(rename_err.into());
                        }
                        Ok(())
                    });
                let diag_note = match write_status {
                    Ok(()) => format!("diagnostic: {}", diagnostic_path.display()),
                    Err(write_err) => format!(
                        "failed to write diagnostic {}: {write_err}",
                        diagnostic_path.display()
                    ),
                };
                let subject = match &diagnostic.test {
                    Some(test) => format!("`{}` (test `{test}`)", diagnostic.runner),
                    None => format!("`{}`", diagnostic.runner),
                };
                let hint =
                    if !diagnostic.rerun_args.is_empty() && !diagnostic.exclude_args.is_empty() {
                        format!(
                            "; rerun separately with `{}` or exclude with `{}`",
                            diagnostic.rerun_args.join(" "),
                            diagnostic.exclude_args.join(" ")
                        )
                    } else if !diagnostic.rerun_args.is_empty() {
                        format!(
                            "; rerun separately with `{}`",
                            diagnostic.rerun_args.join(" ")
                        )
                    } else {
                        String::new()
                    };
                let timings_section = format_baseline_timings_section(
                    &diagnostic.completed_timings,
                    &diagnostic.runner,
                    diagnostic.elapsed_seconds,
                    "timed out",
                    diagnostic.total_baselines,
                );
                let summary_section = format_log_summary_section(&diagnostic.log_summary);
                let message = format!(
                    "baseline timeout in stage `{}` for {subject}: elapsed {:.3}s exceeded budget {}s (increase with --baseline-timeout <SECONDS>; completed {}/{} baselines; partial baseline was not used as a complete trace); {diag_note}; log: {}{hint}{timings_section}{summary_section}",
                    diagnostic.stage,
                    diagnostic.elapsed_seconds,
                    diagnostic.budget_seconds,
                    diagnostic.completed_baselines,
                    diagnostic.total_baselines,
                    diagnostic.log.display()
                );
                return Err(BaselineError::Timeout {
                    diagnostic,
                    wrapper_grace_outcomes: wrapper_grace_counter.as_ref().map(|c| c.snapshot()),
                    message,
                }
                .into());
            }
            Ok(BaselinePoolError::Failed(mut diagnostic)) => {
                diagnostic.completed_baselines =
                    completed_baselines.load(std::sync::atomic::Ordering::Acquire);
                diagnostic.completed_timings = collect_completed_timings();
                let timings_section = format_baseline_timings_section(
                    &diagnostic.completed_timings,
                    &diagnostic.runner,
                    diagnostic.elapsed_seconds,
                    "failed",
                    diagnostic.total_baselines,
                );
                let summary_section = format_log_summary_section(&diagnostic.log_summary);
                let message = format!(
                    "the tests in `{}` {}; full output: {}{timings_section}{summary_section}",
                    diagnostic.runner,
                    diagnostic.reason,
                    diagnostic.log.display()
                );
                return Err(BaselineError::Failed {
                    diagnostic,
                    wrapper_grace_outcomes: wrapper_grace_counter.as_ref().map(|c| c.snapshot()),
                    message,
                }
                .into());
            }
            Err(other) => return Err(other),
        },
    };
    let baseline_test: Duration = if options.progress {
        session
            .binaries
            .iter()
            .fold(Duration::ZERO, |acc, b| acc.saturating_add(b.baseline))
    } else {
        Duration::ZERO
    };
    let source_work = |count: usize| {
        let tests: Vec<Duration> = session.binaries.iter().map(|b| b.baseline).collect();
        // As the builds of mutants took so far; before the first of them, a guess.
        let build = changed_sources.mean_rebuild().unwrap_or(first_rebuild);
        progress::Work::of_builds(count, build, &tests)
    };

    // 6. Plan every site, run the mutants, and put the findings together.
    clock.enter(Stage::Mutants);
    let mut disabled_beyond_skipped: Vec<(usize, bool)> = Vec::new();
    // Where code that this build leaves out was named: a function is one place, however
    // many sites it is.
    let mut places_left_out: BTreeSet<(&PathBuf, usize, usize)> = BTreeSet::new();
    for file in &files {
        for site in &file.sites {
            if disabled.contains(&site.id) && options.rules.may_select(site) {
                let is_beyond = beyond.contains(&site.id);
                let fallback = options.rebuild
                    && !is_beyond
                    && !unviable_body(site, &exact)
                    && !instrument::source_mutants(site).is_empty();
                let unviable = unviable_body(site, &exact);
                if unviable {
                    report.unviable_mutants += 1;
                } else if !fallback {
                    report.skipped_sites += 1;
                }
                if is_beyond {
                    disabled_beyond_skipped.push((report.skipped.len(), unviable));
                }
                report.skipped.push(report::SkippedSite::new(
                    report::location(&file.display, site),
                    file.lines.position(&file.original, site.end),
                    if fallback {
                        report::SkipReason::ProbeReplacedBySourceRebuild
                    } else {
                        report::SkipReason::ProbeCompileError
                    },
                    skipped_probe_diagnostic(site, repairs.get(&site.id).map(String::as_str)),
                ));
            }
        }
        if !options.rebuild && !options.source_only {
            for site in &file.rebuild_sites {
                // What `--rebuild` would find nothing to build for is not told to need it.
                if left_out.has_no_mutant(file, (site.start, site.end)) {
                    if places_left_out.insert((&file.path, site.start, site.end)) {
                        report.skipped.push(site_left_out(&left_out, file, site));
                    }
                    continue;
                }
                report.skipped.push(report::SkippedSite::new(
                    report::location(&file.display, site),
                    file.lines.position(&file.original, site.end),
                    report::SkipReason::RequiresSourceRebuild,
                    None,
                ));
            }
        }
    }
    if options.source_only
        && !options.doc
        && options.nextest.is_none()
        && !session.binaries.is_empty()
        && session
            .binaries
            .iter()
            .all(|bin| matches!(bin.runner, Runner::Exe(_)) && bin.tests.is_empty())
    {
        let doc_hint = if package.targets.iter().any(|t| t.doctest) {
            " (pass `--doc` to include doc tests)"
        } else {
            ""
        };
        eprintln!(
            "tmt: warning: baseline executed 0 tests in `{}`; surviving mutants may be untested{doc_hint}",
            report::sanitize_inline(&package.name)
        );
    }
    if let (Some(checkpoint), Some(identity), Some(path)) =
        (&checkpoint, &identity, checkpoint_path)
    {
        if options.progress
            && let Some(why) = identity.change_since(path, &package.name)
        {
            eprintln!("tmt: checkpoint: {why}");
        }
        checkpoint.start(
            &identity.digest,
            identity.recorded(
                path,
                serde_json::json!({
                    "package": &package.name,
                    "analysis": crate::campaign_identity::settings_of(&report.analysis)?,
                    "runners": session.binaries.iter().map(|bin| &bin.name).collect::<Vec<_>>(),
                    "jobs": options.jobs, "tool_version": env!("CARGO_PKG_VERSION")
                }),
            ),
        )?;
    }
    let phase = |name: &str, keys: Vec<String>| -> Result<Option<Phase<'_>>> {
        let total = keys.len();
        // A file for several packages has the phases of each.
        let recorded = if options.checkpoint_file.is_some() {
            format!("{}: {name}", package.name)
        } else {
            name.to_owned()
        };
        let started = checkpoint
            .as_ref()
            .zip(identity.as_ref().map(|identity| identity.digest.as_str()))
            .map(|(checkpoint, identity)| checkpoint.begin(&recorded, identity, keys))
            .transpose()?;
        if let Some(phase) = &started
            && phase.reused() > 0
            && options.progress
        {
            eprintln!(
                "tmt: checkpoint: reused {}/{total} cached results for {name} ({} remaining)",
                phase.reused(),
                phase.pending()
            );
        }
        Ok(started)
    };
    let probe_phase = |name: &str, jobs: &[Job]| -> Result<Option<Phase<'_>>> {
        if checkpoint.is_none() {
            return Ok(None);
        }
        let locations: BTreeMap<_, _> = files
            .iter()
            .flat_map(|file| {
                file.sites
                    .iter()
                    .map(|site| (site.id, (&file.display, site.line, site.column, &site.text)))
            })
            .collect();
        let keys = jobs
            .iter()
            .map(|job| {
                let tests = job
                    .tests
                    .iter()
                    .map(|(bin, selected)| (&session.binaries[*bin].name, selected))
                    .collect::<Vec<_>>();
                serde_json::to_string(&(locations.get(&job.site), job.mutation.encode(), tests))
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        phase(name, keys)
    };
    let scratch = work.clone();
    let mut jobs: Vec<Job> = vec![];
    // Sites whose mutant could not be run as a probe for what it is. With `--rebuild`
    // they are built from the source instead; without, they are counted.
    let mut not_evaluated: HashSet<u32> = HashSet::new();
    let mut site_work: Vec<SiteWork> = vec![];
    // `(index of the finding, job of its first surviving mutant)`.
    let mut effect_jobs: Vec<(usize, usize)> = vec![];
    for file in &files {
        let additional_bin = file
            .compiled_by
            .iter()
            .any(|root| bin_suffixes.contains_key(root));
        let unbuilt_bin = additional_bin && !built_sources.contains(file);
        // Pre-index active arithmetic and cast-probe spans once per file to avoid O(sites^2)
        // linear scans and repeated `syn::parse_str` during site planning.
        let mut primitive_arith_spans: HashSet<(usize, usize)> = HashSet::new();
        let mut primitive_cmp_spans: HashSet<(usize, usize)> = HashSet::new();
        let mut cast_probe_spans: std::collections::HashMap<(usize, usize), (u32, u32)> =
            std::collections::HashMap::new();
        for other in file.sites.iter().filter(|s| !disabled.contains(&s.id)) {
            if matches!(other.kind, SiteKind::Cmp { .. })
                && session
                    .binaries
                    .iter()
                    .any(|b| b.trace.bounds.contains_key(&other.id))
            {
                primitive_cmp_spans.insert((other.start, other.end));
            }
            if let SiteKind::Arith { cast_probes, .. } = &other.kind {
                let seen = session.merged(|t| t.arith.get(&other.id), plan::ArithObs::merge);
                if !seen.opaque && (seen.same || seen.differs || seen.same2 || seen.differs2) {
                    primitive_arith_spans.insert((other.start, other.end));
                }
                for &(slot, start, end) in cast_probes {
                    cast_probe_spans
                        .entry((start, end))
                        .or_insert((other.id, slot));
                }
            }
        }
        let primitive = |from: usize, to: usize| {
            let Some(mut text) = file.original.get(from..to) else {
                return false;
            };
            let mut start = from;
            loop {
                let trimmed = text.trim_start();
                start += text.len() - trimmed.len();
                text = trimmed.trim_end();
                if text.starts_with('(')
                    && text.ends_with(')')
                    && matches!(syn::parse_str::<syn::Expr>(text), Ok(syn::Expr::Paren(_)))
                    && let Some(inner) = text
                        .strip_prefix('(')
                        .and_then(|inner| inner.strip_suffix(')'))
                {
                    start += 1;
                    text = inner;
                } else {
                    break;
                }
            }
            primitive_arith_spans.contains(&(start, start + text.len()))
        };
        let cast_bounds = |from: usize, to: usize| -> Option<(i128, i128)> {
            let &(owner_id, slot) = cast_probe_spans.get(&(from, to))?;
            let mut recorded = session
                .binaries
                .iter()
                .filter_map(|b| b.trace.cast_bounds.get(&(owner_id, slot)));
            let first = recorded.next()?;
            if recorded.all(|other| other == first) {
                *first
            } else {
                None
            }
        };
        let primitive_cmp = |from: usize, to: usize| primitive_cmp_spans.contains(&(from, to));
        for site in file.sites.iter().filter(|s| !disabled.contains(&s.id)) {
            // A site that is there for its neighbours. Of a comparison they need to know
            // that it cannot come out otherwise; nothing else is said of it.
            let muted = !options.rules.may_select(site);
            if muted && !matches!(site.kind, SiteKind::Cmp { .. }) {
                continue;
            }
            let verify_site = options.verify || beyond.contains(&site.id);
            let plan = match session.plan(
                &file.display,
                site,
                verify_site,
                &primitive,
                &primitive_cmp,
                &cast_bounds,
            ) {
                Planned::Unreached | Planned::Nothing | Planned::NotEvaluated if muted => continue,
                Planned::Plan(plan) if muted && !plan.cannot_differ => continue,
                // Code that did not change is not said to be unreached here: that takes
                // a run of the whole.
                Planned::Unreached if beyond.contains(&site.id) => continue,
                Planned::Unreached
                    if unbuilt_bin || left_out.is_certain(file, (site.start, site.end)) =>
                {
                    // No test can reach it: that is not a matter of the tests.
                    if places_left_out.insert((&file.path, site.start, site.end)) {
                        report.skipped.push(site_left_out(&left_out, file, site));
                    }
                    continue;
                }
                Planned::Unreached if additional_bin && options.rebuild => {
                    not_evaluated.insert(site.id);
                    continue;
                }
                Planned::Unreached => {
                    // A function is one place, however many sites it is.
                    let at = report::location(&file.display, site);
                    if !report
                        .unreached
                        .last()
                        .is_some_and(|last| last.same_place(&at))
                    {
                        report.unreached.push(at);
                    }
                    continue;
                }
                Planned::Nothing => continue,
                Planned::NotEvaluated => {
                    not_evaluated.insert(site.id);
                    continue;
                }
                Planned::Plan(plan) => plan,
            };
            let mut add =
                |mutation: Mutation, tests_of: &dyn Fn(&TestBinary) -> BTreeSet<String>| {
                    jobs.push(session.job(site.id, mutation, tests_of));
                    jobs.len() - 1
                };
            let reached_tests: Vec<String> = if plan.gaps.is_empty() {
                vec![]
            } else {
                session
                    .binaries
                    .iter()
                    .flat_map(|bin| bin.names_of((plan.reaching)(bin)))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect()
            };
            // Not where the tests are said to be weaker than they were: what earlier tests
            // found out is no equivalent mutant.
            let fixed = (!plan.gaps.is_empty() && !beyond.contains(&site.id))
                .then(|| {
                    let of_file = fixed_operands.get(&file.path)?;
                    let known = of_file.get(&(site.start, site.end)).copied();
                    session.fixed_operands(site, known, &not_constant)
                })
                .flatten();
            let gaps = plan
                .gaps
                .into_iter()
                .map(
                    |PlannedGap {
                         mut finding,
                         survivors,
                         constant_expr,
                     }| {
                        if let [mutation] = survivors[..] {
                            finding.at_mut().origin.mutant =
                                mutation.further_gap().unwrap_or_default();
                        }
                        if let Finding::InputGap { ref mut tests, .. } = finding {
                            *tests = reached_tests.clone();
                        }
                        if let Some(fixed) = fixed {
                            report::mark_fixed(&mut finding, site, fixed);
                        }
                        // The trace says no test can notice. Confirm by running every test
                        // that reaches the site against the listed survivors.
                        let confirm = if verify_site {
                            survivors
                                .into_iter()
                                .map(|m| add(m, &*plan.reaching))
                                .collect()
                        } else {
                            vec![]
                        };
                        (finding, confirm, constant_expr)
                    },
                )
                .collect();
            let infected = &plan.infected;
            let runs = plan
                .run
                .iter()
                .map(|m| (*m, add(*m, &|bin| infected(bin, *m))))
                .collect();
            site_work.push(SiteWork {
                file: &file.display,
                site,
                gaps,
                constant: plan.constant,
                cannot_differ: plan.cannot_differ,
                redundant_logic_swap: plan.redundant_logic_swap,
                runs,
            });
        }
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum EarlierVerdict {
        Killed,
        Survived,
        Unknown,
    }
    let mut earlier_verdict: BTreeMap<usize, EarlierVerdict> = BTreeMap::new();
    let mut skipped_beyond_jobs: HashSet<usize> = HashSet::new();
    let mut weakened_skip_reason: Option<report::WeakenedSkipReason> = None;
    let mut compared_earlier_jobs: HashSet<usize> = HashSet::new();

    let scoped_indices: Vec<usize> = (0..jobs.len())
        .filter(|&j| !beyond.contains(&jobs[j].site))
        .collect();
    let mut confirm_beyond_jobs: HashSet<usize> = HashSet::new();
    let mut redundant_beyond_jobs: HashSet<usize> = HashSet::new();
    let mut beyond_order: Vec<usize> = Vec::new();
    {
        let mut seen_beyond = HashSet::new();
        for item in site_work.iter().filter(|w| beyond.contains(&w.site.id)) {
            for (_, confirm, _) in &item.gaps {
                for &j in confirm {
                    if seen_beyond.insert(j) {
                        confirm_beyond_jobs.insert(j);
                        beyond_order.push(j);
                    }
                }
            }
        }
        for item in site_work.iter().filter(|w| beyond.contains(&w.site.id)) {
            for &(m, j) in &item.runs {
                if m == Mutation::LogicSwap && item.redundant_logic_swap {
                    redundant_beyond_jobs.insert(j);
                } else if seen_beyond.insert(j) {
                    beyond_order.push(j);
                }
            }
        }
        for (j, job) in jobs.iter().enumerate() {
            if beyond.contains(&job.site) && seen_beyond.insert(j) {
                beyond_order.push(j);
            }
        }
    }
    let changed_test_fns: Option<BTreeSet<String>> =
        (changed_test_fns_possible && !changed_test_fns.is_empty()).then_some(changed_test_fns);
    let site_matches_changed = |site: u32, fns: &BTreeSet<String>| {
        session.binaries.iter().any(|b| match &b.runner {
            Runner::Doc { .. } | Runner::Nextest { .. } | Runner::Custom { .. } => {
                b.trace.site_reached_by(site, |_| true)
            }
            Runner::Isolated { test, .. } => b.trace.site_reached_by(site, |t| {
                t != test || crate::weakened_scope::test_name_matches_changed(t, fns)
            }),
            Runner::Exe(_) => b.trace.site_reached_by(site, |t| {
                (!b.tests.is_empty() && !b.tests.contains(t))
                    || crate::weakened_scope::test_name_matches_changed(t, fns)
            }),
        })
    };
    let mut weakened_narrowed = false;
    let mut narrowed_out_sites = 0usize;
    let mut narrowed_out_mutants = 0usize;
    let mut weakened_capped = false;
    let mut capped_beyond_count = 0usize;
    let mut effective_beyond_sites: usize = beyond.len();
    let mut active_beyond_sites: HashSet<u32> = beyond.clone();
    if !beyond_order.is_empty() {
        let all_beyond_mutants = beyond_order.len();
        let all_beyond_work = beyond_order.iter().fold(Duration::ZERO, |sum, &j| {
            let job_time = jobs[j].tests.iter().fold(Duration::ZERO, |s, (bin, _)| {
                s.saturating_add(
                    session
                        .binaries
                        .get(*bin)
                        .map_or(Duration::ZERO, |b| b.baseline),
                )
            });
            sum.saturating_add(job_time)
        });
        let eff_workers = options.jobs.max(1).min(all_beyond_mutants);
        let all_beyond_est = all_beyond_work / u32::try_from(eff_workers).unwrap_or(u32::MAX);
        let may_narrow = matches!(
            options.weakened_tests,
            crate::weakened_scope::WeakenedTestsMode::Auto
                | crate::weakened_scope::WeakenedTestsMode::ChangedFns
        );
        let narrowed_order: Option<Vec<usize>> = if may_narrow {
            changed_test_fns.as_ref().map(|fns| {
                beyond_order
                    .iter()
                    .copied()
                    .filter(|&j| site_matches_changed(jobs[j].site, fns))
                    .collect()
            })
        } else {
            None
        };
        let decision =
            crate::weakened_scope::decide_weakened_plan(crate::weakened_scope::WeakenedPlanInput {
                mode: options.weakened_tests,
                explicit_cap: options.max_weakened_mutants,
                scoped_mutants: scoped_indices.len(),
                all_beyond_mutants,
                narrowed_beyond_mutants: narrowed_order.as_ref().map(Vec::len),
                all_beyond_est,
            });
        if let Some(warning) = &decision.warning {
            eprintln!("tmt: {}", report::sanitize_inline(warning));
        }
        if decision.narrow_to_changed_fns
            && let Some(narrowed) = narrowed_order
            && let Some(fns) = changed_test_fns.as_ref()
        {
            let kept: HashSet<usize> = narrowed.iter().copied().collect();
            for &j in &beyond_order {
                if !kept.contains(&j) {
                    skipped_beyond_jobs.insert(j);
                }
            }
            beyond_order = narrowed;
            weakened_narrowed = true;
            // Include narrowed `NotEvaluated` beyond sites as well as sites with kept jobs.
            active_beyond_sites = beyond
                .iter()
                .copied()
                .filter(|&site_id| site_matches_changed(site_id, fns))
                .collect();
            effective_beyond_sites = active_beyond_sites.len();
            let dropped_beyond_sites = beyond.len().saturating_sub(effective_beyond_sites);
            narrowed_out_mutants = all_beyond_mutants.saturating_sub(beyond_order.len());
            narrowed_out_sites = dropped_beyond_sites;
            report.sites = report.sites.saturating_sub(dropped_beyond_sites);
        } else if decision.prioritize_changed_fns
            && let Some(fns) = changed_test_fns.as_ref()
        {
            beyond_order = crate::weakened_scope::prioritize_beyond_order(
                &beyond_order,
                &confirm_beyond_jobs,
                &redundant_beyond_jobs,
                |j| site_matches_changed(jobs[j].site, fns),
            );
        }
        if let Some(cap) = decision.cap
            && beyond_order.len() > cap
        {
            let dropped = beyond_order.split_off(cap);
            capped_beyond_count = dropped.len();
            skipped_beyond_jobs.extend(dropped);
            weakened_capped = true;
        }
    } else if !beyond.is_empty()
        && options.weakened_tests == crate::weakened_scope::WeakenedTestsMode::ChangedFns
        && let Some(fns) = changed_test_fns.as_ref()
    {
        weakened_narrowed = true;
        active_beyond_sites = beyond
            .iter()
            .copied()
            .filter(|&site_id| site_matches_changed(site_id, fns))
            .collect();
        effective_beyond_sites = active_beyond_sites.len();
        let dropped_beyond_sites = beyond.len().saturating_sub(effective_beyond_sites);
        narrowed_out_sites = dropped_beyond_sites;
        report.sites = report.sites.saturating_sub(dropped_beyond_sites);
    }
    if weakened_narrowed && !disabled_beyond_skipped.is_empty() {
        for &(idx, unviable) in disabled_beyond_skipped.iter().rev() {
            if unviable {
                report.unviable_mutants = report.unviable_mutants.saturating_sub(1);
            } else {
                report.skipped_sites = report.skipped_sites.saturating_sub(1);
            }
            report.skipped.remove(idx);
        }
    }
    let scheduled_beyond_sites: HashSet<u32> = beyond_order.iter().map(|&j| jobs[j].site).collect();
    let has_predicted_beyond_gap = site_work.iter().any(|w| {
        scheduled_beyond_sites.contains(&w.site.id) && w.gaps.iter().any(|(_, c, _)| !c.is_empty())
    });

    let build_earlier_sources = || -> Option<Vec<(&SourceFile, String)>> {
        if !earlier_test_modules_valid {
            return None;
        }
        tests_changed
            .iter()
            .map(|(path, hunks)| {
                let file = files.iter().find(|file| file.path == *path)?;
                let mut orig_places: Vec<((usize, usize), &str)> = hunks
                    .iter()
                    .map(|hunk| (scope::range_of(&file.original, hunk), hunk.old.as_str()))
                    .collect();
                orig_places.sort_by_key(|((from, _), _)| std::cmp::Reverse(*from));
                let mut orig_restored = file.original.clone();
                for ((from, to), old) in orig_places {
                    if from > to || to > orig_restored.len() {
                        return None;
                    }
                    orig_restored.replace_range(from..to, old);
                }
                instrument::parse_source(&orig_restored).ok()?;

                let rendered = file.rendered.as_ref()?;
                let mut places = hunks
                    .iter()
                    .map(|hunk| {
                        let (from, to) = scope::range_of(&file.original, hunk);
                        Some((rendered.copied(from, to)?, hunk.old.as_str()))
                    })
                    .collect::<Option<Vec<_>>>()?;
                places.sort_by_key(|((from, _), _)| std::cmp::Reverse(*from));
                let mut text = rendered.text.clone();
                for ((from, to), old) in places {
                    text.replace_range(from..to, old);
                }
                Some((file, text))
            })
            .collect()
    };

    let build_earlier_session = |build_out: &std::process::Output| -> Result<Session> {
        let names: Vec<&str> = test_packages.iter().map(|p| p.name.as_str()).collect();
        let earlier_built = parse_build_output(&String::from_utf8_lossy(&build_out.stdout), &names);
        let default_baseline = session
            .binaries
            .iter()
            .map(|b| b.baseline)
            .max()
            .unwrap_or(Duration::from_secs(5));
        let default_traced = session
            .binaries
            .iter()
            .map(|b| b.traced)
            .max()
            .unwrap_or(default_baseline);
        let mut earlier_binaries = Vec::new();
        if selection.enabled() {
            for (name, exe, owner, kind) in earlier_built.test_binaries {
                if !artifact_target_selected(&name, &kind, selection) {
                    continue;
                }
                let Some(owner_package) = test_packages.iter().find(|p| p.name == owner) else {
                    continue;
                };
                let cwd = in_copy(
                    owner_package
                        .manifest_path
                        .parent()
                        .expect("manifest has a parent"),
                )?;
                let custom =
                    Harnesses::of_manifest(&cwd.join("Cargo.toml")).is_custom(&name, &kind);
                let mut selected: Vec<(String, Runner)> = vec![];
                match harness::plan(custom, selection, |args| ask(&exe, args, &cwd))? {
                    harness::Plan::LeftOut => {}
                    harness::Plan::Whole => selected.push((
                        format!("{owner}::{}::{name}", kind.join("+")),
                        Runner::Custom {
                            exe,
                            wrapper: wrapper.clone(),
                        },
                    )),
                    harness::Plan::Libtest => {
                        let all = list_tests(
                            &exe,
                            &cwd,
                            &work,
                            false,
                            true,
                            work_lock.as_deref(),
                            baseline_budget,
                        )?;
                        let ignored = list_tests(
                            &exe,
                            &cwd,
                            &work,
                            true,
                            true,
                            work_lock.as_deref(),
                            baseline_budget,
                        )?;
                        for test in all {
                            let was_ignored = ignored.contains(&test);
                            if selection.matches_test(&test, was_ignored) {
                                selected.push((
                                    format!("{owner}::{}::{name}::{test}", kind.join("+")),
                                    Runner::Isolated {
                                        exe: exe.clone(),
                                        test,
                                        ignored: was_ignored,
                                        wrapper: wrapper.clone(),
                                    },
                                ));
                            }
                        }
                    }
                }
                for (full_name, runner) in selected {
                    let matched_curr = session.binaries.iter().find(|b| b.name == full_name);
                    earlier_binaries.push(TestBinary {
                        name: full_name,
                        cwd: cwd.clone(),
                        marks: marks.clone(),
                        git_ceiling: work.clone(),
                        work_lock: work_lock.clone(),
                        tests: BTreeSet::new(),
                        runner,
                        baseline: matched_curr.map_or(default_baseline, |b| b.baseline),
                        untraced_baseline: matched_curr.and_then(|b| b.untraced_baseline),
                        timeout_diagnostic: std::sync::Once::new(),
                        traced: matched_curr.map_or(default_traced, |b| b.traced),
                        timeout: options.timeout_seconds.map(Duration::from_secs),
                        wrapper_grace: options.wrapper_grace,
                        wrapper_grace_counter: wrapper_grace_counter.clone(),
                        report_slow: options.progress,
                        disable_proptest_persistence,
                        baseline_threads,
                        filtered_timings: Default::default(),
                        test_times: Default::default(),
                        trace: Trace::default(),
                        effects_baseline: std::sync::OnceLock::new(),
                    });
                }
            }
        } else {
            for (name, exe, owner, kind) in earlier_built.test_binaries {
                let Some(owner_package) = test_packages.iter().find(|p| p.name == owner) else {
                    continue;
                };
                let cwd = in_copy(
                    owner_package
                        .manifest_path
                        .parent()
                        .expect("manifest has a parent"),
                )?;
                let custom =
                    Harnesses::of_manifest(&cwd.join("Cargo.toml")).is_custom(&name, &kind);
                let bin_name = if owner == package.name {
                    name
                } else {
                    format!("{owner}::{name}")
                };
                // Asked anew: the harness is a test file too, and may have been another.
                let planned = harness::plan(custom, selection, |args| ask(&exe, args, &cwd))?;
                let whole = planned != harness::Plan::Libtest;
                let (runner, known_tests): (Runner, BTreeSet<String>) = if whole {
                    let exe = exe.clone();
                    (Runner::Custom { exe, wrapper: None }, BTreeSet::new())
                } else {
                    let all = list_tests(
                        &exe,
                        &cwd,
                        &work,
                        false,
                        false,
                        work_lock.as_deref(),
                        baseline_budget,
                    )
                    .unwrap_or_default();
                    let ignored = list_tests(
                        &exe,
                        &cwd,
                        &work,
                        true,
                        false,
                        work_lock.as_deref(),
                        baseline_budget,
                    )
                    .unwrap_or_default();
                    (
                        Runner::Exe(exe.clone()),
                        all.difference(&ignored).cloned().collect(),
                    )
                };
                let current = session.binaries.iter().find(|b| b.name == bin_name);
                let as_now = |b: &&TestBinary| matches!(b.runner, Runner::Custom { .. }) == whole;
                if let Some(curr) = current.filter(as_now) {
                    let mut cloned = curr.with_executable(exe);
                    cloned.tests = known_tests;
                    earlier_binaries.push(cloned);
                } else {
                    earlier_binaries.push(TestBinary {
                        name: bin_name,
                        cwd,
                        marks: marks.clone(),
                        git_ceiling: work.clone(),
                        work_lock: work_lock.clone(),
                        tests: known_tests,
                        runner,
                        baseline: default_baseline,
                        untraced_baseline: None,
                        timeout_diagnostic: std::sync::Once::new(),
                        traced: default_traced,
                        timeout: options.timeout_seconds.map(Duration::from_secs),
                        wrapper_grace: options.wrapper_grace,
                        wrapper_grace_counter: wrapper_grace_counter.clone(),
                        report_slow: options.progress,
                        disable_proptest_persistence,
                        baseline_threads,
                        filtered_timings: Default::default(),
                        test_times: Default::default(),
                        trace: Trace::default(),
                        effects_baseline: std::sync::OnceLock::new(),
                    });
                }
            }
        }
        for bin in &session.binaries {
            if matches!(bin.runner, Runner::Doc { .. }) {
                earlier_binaries.push(bin.with_executable(PathBuf::new()));
            }
        }
        Ok(Session {
            rules: crate::rules::RuleFilter::default(),
            progress: options.progress,
            serial_timeout_rechecks: options.serial_timeout_rechecks,
            package_dir: session.package_dir.clone(),
            binaries: earlier_binaries,
        })
    };

    // Builds of a mutant, a change undone, a witness or the tests as they were that ended without the compiler
    // judging the code (`SourceBuild::Failed`): reported, and they keep the run from
    // passing in every mode.
    let failed_builds = std::cell::Cell::new(0usize);
    // The targets that may compile a test file as it was (its own target, or the one
    // whose module it is): those of the tested packages, without their build scripts.
    let test_roots: BTreeSet<PathBuf> = test_packages
        .iter()
        .flat_map(|p| &p.targets)
        .filter(|t| !t.kind.iter().any(|k| k == "custom-build"))
        .filter_map(|t| in_copy(&t.src_path).ok())
        .collect();
    // Writes the test files of the earlier tests, or of the current ones, through the
    // check that the next build compiles them (formal/tla/SourceRebuild.tla).
    let write_test_module = |path: &Path, text: &Option<String>| -> Result<()> {
        match text {
            Some(text) => {
                if fs::read_to_string(path).map_or(true, |on_disk| on_disk != *text) {
                    changed_sources.changed_where_read(path, &test_roots);
                }
                state.write_creating_dirs(path, text)
            }
            None => state.remove_if_exists(path, &workspace),
        }
    };
    // The files that the units of the build of the tests compiled, by the dep-info of
    // each. A source file that none of them read (`src/main.rs` under `--lib`, a module
    // that a feature leaves out) need not be compiled by the next build: it only must
    // not be reused stale by a unit that reads it.
    let built_files = BuiltSources::files_of(&build.artifacts, &copy);
    let write_source = |file: &SourceFile, text: &str| -> Result<()> {
        let key = comparable_path(&file.path);
        let built = file.compiled_by.iter().any(|root| {
            built_files
                .get(&comparable_path(root))
                .is_some_and(|files| files.contains(&key))
        });
        if !built && fs::read_to_string(&file.path).map_or(true, |on_disk| on_disk != text) {
            changed_sources.changed_where_read(&file.path, &file.compiled_by);
        }
        changed_sources.write(&state, &file.path, &file.compiled_by, built, text)
    };
    let write_earlier_sources = |earlier: &[(&SourceFile, String)]| -> Result<()> {
        for (file, text) in earlier {
            write_source(file, &format!("{text}{}", suffix_for(file)))?;
        }
        for (path, _, earlier_text) in &earlier_test_modules {
            write_test_module(path, earlier_text)?;
        }
        Ok(())
    };
    let write_current_sources = |earlier: &[(&SourceFile, String)]| -> Result<()> {
        for (file, _) in earlier {
            let rendered = file.rendered.as_ref().expect("rendered before building");
            write_source(file, &format!("{}{}", rendered.text, suffix_for(file)))?;
        }
        for (path, current_text, _) in &earlier_test_modules {
            write_test_module(path, current_text)?;
        }
        Ok(())
    };
    // The tests as they were, written, built and run on the code as it is: their session
    // if they pass, or why the weakened-test checks are skipped (said to the user). The
    // tests as they were are left written either way. A refusal is confirmed with the
    // tests as they are (`build_confirmed`).
    let precheck_earlier = |earlier: &[(&SourceFile, String)]| -> Result<
        std::result::Result<Session, report::WeakenedSkipReason>,
    > {
        write_earlier_sources(earlier)?;
        let precheck = match build_confirmed(&mut || write_current_sources(earlier), &mut || {
            write_earlier_sources(earlier)
        })? {
            (SourceBuild::Built, Some(build_out)) => {
                let earlier_session = build_earlier_session(&build_out)?;
                if earlier_session.binaries.is_empty() && selection.is_narrowing() {
                    EarlierPrecheck::NoneSelected
                } else {
                    let all: Vec<&TestBinary> = earlier_session.binaries.iter().collect();
                    match run_source_tests(&all, 1)? {
                        Outcome::Pass => return Ok(Ok(earlier_session)),
                        outcome => EarlierPrecheck::Ran(outcome),
                    }
                }
            }
            (SourceBuild::Failed(why), _) => {
                failed_builds.set(failed_builds.get() + 1);
                EarlierPrecheck::BuildFailed(why)
            }
            _ => EarlierPrecheck::Refused,
        };
        let (reason, note) =
            earlier_skip(&precheck, has_production_changes).expect("only a pass goes on");
        session.note(&note);
        Ok(Err(reason))
    };
    // The build that put the tests as they are back failed: what follows runs no tests
    // (the binaries are of the tests as they were, or gone) and is left not evaluated, as
    // after an interruption, which `report.interrupted` stands for until the end of the
    // run; the run is not reported interrupted (formal/tla/WeakenedPrecheck.tla).
    let tests_not_put_back = std::cell::Cell::new(false);
    let restore_current_after_earlier = |earlier: &[(&SourceFile, String)],
                                         report_interrupted: &mut bool|
     -> Result<()> {
        write_current_sources(earlier)?;
        if !crate::interrupt::is_interrupted() {
            // The binaries of the tests as they are: what the next mutant runs.
            let not_put_back = |why: &str, report_interrupted: &mut bool| {
                failed_builds.set(failed_builds.get() + 1);
                session.note(&format!(
                    "the crate was not rebuilt once its tests were put back as they are; the rest of the run is not evaluated: {why}"
                ));
                tests_not_put_back.set(true);
                *report_interrupted = true;
                for bin in &session.binaries {
                    if let Some(exe) = bin.runner.executable() {
                        let _ = fs::remove_file(exe);
                    }
                }
            };
            match build_changed(false) {
                Ok((SourceBuild::Built, _)) => {}
                Ok((SourceBuild::Failed(why), _)) => not_put_back(&why, report_interrupted),
                // The code and tests as they are built before: what refuses them now is
                // not the code.
                Ok((SourceBuild::Refused, _)) => {
                    not_put_back("the compiler refused the code as it is", report_interrupted);
                }
                Err(err)
                    if crate::interrupt::is_interrupted()
                        || crate::interrupt::is_interrupted_err(&err) =>
                {
                    *report_interrupted = true;
                    for bin in &session.binaries {
                        if let Some(exe) = bin.runner.executable() {
                            let _ = fs::remove_file(exe);
                        }
                    }
                }
                Err(err) => return Err(err),
            }
        } else {
            *report_interrupted = true;
            for bin in &session.binaries {
                if let Some(exe) = bin.runner.executable() {
                    let _ = fs::remove_file(exe);
                }
            }
        }
        Ok(())
    };

    let has_workspace_build_script = metadata.packages.iter().any(|p| {
        p.targets
            .iter()
            .any(|t| t.kind.iter().any(|k| k == "custom-build"))
    });
    let can_preserve_binaries = options.audit.is_none()
        && !has_workspace_build_script
        && session
            .binaries
            .iter()
            .all(|b| b.runner.executable().is_some());
    let mut results: Vec<JobResult> = (0..jobs.len())
        .map(|_| JobResult::not_evaluated())
        .collect();
    let mut beyond_slots: Vec<Option<JobResult>> = vec![None; beyond_order.len()];

    let local_hint = std::cell::Cell::new(false);
    let hinted = batch.map_or(&local_hint, |workspace| &workspace.speed_hint_shown);
    let speed_hint = |elapsed: Duration, timeouts: usize| {
        if options.progress
            && options.speed_hint
            && options.jobs == 1
            && (elapsed > Duration::from_secs(30) || timeouts >= 2)
            && !hinted.replace(true)
        {
            session.note("tip: try --jobs 2 (or higher) to speed up long runs");
        }
    };
    let emit_probe_estimate =
        |batch: &[Job], cp: Option<&crate::checkpoint::Phase<'_>>, label: &str| -> Result<()> {
            if !options.progress {
                return Ok(());
            }
            let mut remaining = 0usize;
            let mut total_work = progress::Work::default();
            for (idx, job) in batch.iter().enumerate() {
                let cached = cp
                    .map(|phase| phase.get::<JobResult>(idx))
                    .transpose()?
                    .flatten()
                    .filter(|r| !r.unable);
                if cached.is_none() {
                    remaining += 1;
                    total_work = total_work.saturating_add(session.job_work(job));
                }
            }
            speed_hint(total_work.least, 0);
            if let Some(msg) = progress::format_initial_estimate(
                true,
                label,
                remaining,
                options.jobs,
                baseline_build,
                baseline_test,
                total_work,
            ) {
                session.note(&msg);
            }
            Ok(())
        };

    let probe_start = Instant::now();
    if beyond_order.is_empty() && skipped_beyond_jobs.is_empty() {
        let probe_checkpoint = probe_phase("probe", &jobs)?;
        emit_probe_estimate(&jobs, probe_checkpoint.as_ref(), "mutant(s)")?;
        results = session.run_jobs_timed(
            &jobs,
            options.jobs,
            "mutants",
            probe_checkpoint.as_ref(),
            &mut clock,
        )?;
        if crate::interrupt::is_interrupted() {
            report.interrupted = true;
        }
        for result in &results {
            report.timeout_rechecks.include(result);
        }
    } else {
        let rev_short = report::short_revision(options.since.as_deref().unwrap_or_default());
        if !beyond_order.is_empty() {
            session.note(&format!(
                "checking {} scoped + {} unchanged mutants for weakened tests since {rev_short} (pass --no-weakened-tests to check changed lines only)",
                scoped_indices.len(),
                beyond_order.len(),
            ));
        }
        if !scoped_indices.is_empty() {
            let scoped_jobs: Vec<Job> = scoped_indices
                .iter()
                .map(|&j| Job {
                    site: jobs[j].site,
                    mutation: jobs[j].mutation,
                    tests: jobs[j].tests.clone(),
                })
                .collect();
            let scoped_cp = probe_phase("probe", &scoped_jobs)?;
            emit_probe_estimate(&scoped_jobs, scoped_cp.as_ref(), "scoped mutant(s)")?;
            let scoped_results = session.run_jobs_timed(
                &scoped_jobs,
                options.jobs,
                "scoped mutants",
                scoped_cp.as_ref(),
                &mut clock,
            )?;
            for (&orig_idx, res) in scoped_indices.iter().zip(scoped_results) {
                report.timeout_rechecks.include(&res);
                results[orig_idx] = res;
            }
        }
        if crate::interrupt::is_interrupted() {
            report.interrupted = true;
        }

        if !report.interrupted && !beyond_order.is_empty() {
            let beyond_jobs: Vec<Job> = beyond_order
                .iter()
                .map(|&j| Job {
                    site: jobs[j].site,
                    mutation: jobs[j].mutation,
                    tests: jobs[j].tests.clone(),
                })
                .collect();
            let beyond_cp = probe_phase("probe_beyond", &beyond_jobs)?;
            emit_probe_estimate(
                &beyond_jobs,
                beyond_cp.as_ref(),
                "unchanged mutant(s) against current tests (upper bound)",
            )?;

            if !can_preserve_binaries {
                session.run_jobs_resumable(
                    &beyond_jobs,
                    &mut beyond_slots,
                    options.jobs,
                    None,
                    "weakened-test checks",
                    beyond_cp.as_ref(),
                    None,
                )?;
                if crate::interrupt::is_interrupted() {
                    report.interrupted = true;
                }
            } else {
                let is_asked_pos = |pos: usize| !redundant_beyond_jobs.contains(&beyond_order[pos]);
                let has_asked_survivor = |slots: &[Option<JobResult>]| {
                    slots.iter().enumerate().any(|(pos, slot)| {
                        is_asked_pos(pos)
                            && slot.as_ref().is_some_and(|r| {
                                !r.unable && !r.unconfirmed_timeout && r.survived.is_some()
                            })
                    })
                };
                // Run 1 predicted-gap canary serially first when available so `-j N` does
                // not waste parallel runs if old tests are incompatible.
                if has_predicted_beyond_gap {
                    session.run_jobs_resumable(
                        &beyond_jobs,
                        &mut beyond_slots,
                        1,
                        Some(1),
                        "weakened-test checks",
                        beyond_cp.as_ref(),
                        Some(&is_asked_pos),
                    )?;
                    if crate::interrupt::is_interrupted() {
                        report.interrupted = true;
                    }
                }
                if !report.interrupted && !has_asked_survivor(&beyond_slots) {
                    session.run_jobs_resumable(
                        &beyond_jobs,
                        &mut beyond_slots,
                        options.jobs,
                        None,
                        "weakened-test checks",
                        beyond_cp.as_ref(),
                        Some(&is_asked_pos),
                    )?;
                    if crate::interrupt::is_interrupted() {
                        report.interrupted = true;
                    }
                }

                if !report.interrupted && has_asked_survivor(&beyond_slots) {
                    if let Some(earlier) = build_earlier_sources() {
                        let need_saved_current = beyond_slots.iter().any(Option::is_none);
                        let mut current_saved_map: BTreeMap<PathBuf, SavedExecutable> =
                            BTreeMap::new();
                        if need_saved_current {
                            for bin in &session.binaries {
                                if let Some(exe) = bin.runner.executable()
                                    && !current_saved_map.contains_key(exe)
                                {
                                    current_saved_map.insert(
                                        exe.to_path_buf(),
                                        SavedExecutable::copy_from(exe)?,
                                    );
                                }
                            }
                        }

                        let precheck_and_compare = (|| -> Result<()> {
                            let earlier_session = match precheck_earlier(&earlier)? {
                                Ok(earlier_session) => earlier_session,
                                Err(reason) => {
                                    weakened_skip_reason = Some(reason);
                                    return Ok(());
                                }
                            };

                            // Earlier tests built and passed baseline! If unstarted `beyond` jobs
                            // remain, save `earlier_session` binaries, restore current sources AND
                            // current binaries back onto their exact original `<exe>` paths (so
                            // `current_exe()` and `--test-wrapper` see identical paths), finish
                            // remaining `beyond` jobs, then restore `earlier` sources and binaries.
                            let mut earlier_saved_map: BTreeMap<PathBuf, SavedExecutable> =
                                BTreeMap::new();
                            if need_saved_current {
                                for bin in &earlier_session.binaries {
                                    if let Some(exe) = bin.runner.executable()
                                        && !earlier_saved_map.contains_key(exe)
                                    {
                                        earlier_saved_map.insert(
                                            exe.to_path_buf(),
                                            SavedExecutable::copy_from(exe)?,
                                        );
                                    }
                                }
                                write_current_sources(&earlier)?;
                                for (exe, saved) in &current_saved_map {
                                    saved.restore_to(exe)?;
                                }
                                session.run_jobs_resumable(
                                    &beyond_jobs,
                                    &mut beyond_slots,
                                    options.jobs,
                                    None,
                                    "weakened-test checks",
                                    beyond_cp.as_ref(),
                                    None,
                                )?;
                            }
                            if crate::interrupt::is_interrupted() {
                                report.interrupted = true;
                                return Ok(());
                            }
                            if need_saved_current {
                                write_earlier_sources(&earlier)?;
                                for (exe, saved) in &earlier_saved_map {
                                    saved.restore_to(exe)?;
                                }
                            }
                            drop(earlier_saved_map);

                            let asked_positions: Vec<usize> = (0..beyond_order.len())
                                .filter(|&pos| {
                                    let orig = beyond_order[pos];
                                    !redundant_beyond_jobs.contains(&orig)
                                        && beyond_slots[pos]
                                            .as_ref()
                                            .is_some_and(|r| r.survived.is_some())
                                })
                                .collect();
                            session.note(&format!(
                                "running {} surviving mutants against the tests as they were at {rev_short}",
                                asked_positions.len()
                            ));
                            let against_all: Vec<Job> = asked_positions
                                .iter()
                                .map(|&pos| {
                                    let orig = beyond_order[pos];
                                    Job {
                                        site: jobs[orig].site,
                                        mutation: jobs[orig].mutation,
                                        tests: (0..earlier_session.binaries.len())
                                            .map(|bin| (bin, None))
                                            .collect(),
                                    }
                                })
                                .collect();
                            let again = earlier_session.run_jobs(
                                &against_all,
                                options.jobs,
                                "mutants, earlier tests",
                                None,
                            )?;
                            for (&pos, res) in asked_positions.iter().zip(again) {
                                report.timeout_rechecks.include(&res);
                                let orig = beyond_order[pos];
                                let verdict = if res.unable || res.unconfirmed_timeout {
                                    EarlierVerdict::Unknown
                                } else if res.survived.is_none() {
                                    compared_earlier_jobs.insert(orig);
                                    EarlierVerdict::Killed
                                } else {
                                    compared_earlier_jobs.insert(orig);
                                    EarlierVerdict::Survived
                                };
                                earlier_verdict.insert(orig, verdict);
                            }
                            if crate::interrupt::is_interrupted() {
                                report.interrupted = true;
                            }
                            Ok(())
                        })();

                        drop(current_saved_map);
                        restore_current_after_earlier(&earlier, &mut report.interrupted)?;
                        match precheck_and_compare {
                            Ok(()) => {}
                            Err(err)
                                if crate::interrupt::is_interrupted()
                                    || crate::interrupt::is_interrupted_err(&err) =>
                            {
                                report.interrupted = true;
                            }
                            Err(err) => return Err(err),
                        }
                    } else {
                        session.note(
                            "not all changed test files could be restored as they were: skipping weakened-test checks",
                        );
                        weakened_skip_reason = Some(if has_production_changes {
                            report::WeakenedSkipReason::IncompatiblePreviousTests
                        } else {
                            report::WeakenedSkipReason::PreviousTestsFailed
                        });
                    }
                }
            }

            if !report.interrupted
                && beyond_slots
                    .iter()
                    .all(|slot| slot.as_ref().is_some_and(|r| !r.unable))
                && let Some(phase) = beyond_cp.as_ref()
            {
                phase.finish_if_complete()?;
            }

            for (pos, slot) in beyond_slots.iter().enumerate() {
                let orig = beyond_order[pos];
                if let Some(res) = slot {
                    report.timeout_rechecks.include(res);
                    results[orig] = res.clone();
                } else if !report.interrupted && weakened_skip_reason.is_some() {
                    skipped_beyond_jobs.insert(orig);
                }
            }
        }
    }

    let probe_elapsed = probe_start.elapsed();
    // 6b. On request, check what the run rests on: that the tests chosen for a mutant
    // are the ones that could fail with it, and that the tests do the same twice.
    if !report.interrupted
        && let Some(wanted) = options.audit
    {
        clock.enter(Stage::Audit);
        match run_audit_phase(
            &session,
            &files,
            &jobs,
            &mut results,
            &mut report.timeout_rechecks,
            &scratch,
            wanted,
            options.jobs,
        ) {
            Ok(audit) => report.audit = Some(audit),
            Err(err)
                if crate::interrupt::is_interrupted()
                    || crate::interrupt::is_interrupted_err(&err) =>
            {
                report.interrupted = true;
            }
            Err(err) => return Err(err),
        }
        if crate::interrupt::is_interrupted() {
            report.interrupted = true;
        }
    }
    clock.enter(Stage::Mutants);
    // 6c fallback when `--audit` or doctest runners prevented `SavedExecutable` lazy precheck.
    let fallback_needed =
        !beyond_order.is_empty() && !can_preserve_binaries && weakened_skip_reason.is_none();
    if !report.interrupted && fallback_needed {
        let asked: Vec<usize> = beyond_order
            .iter()
            .copied()
            .filter(|j| !redundant_beyond_jobs.contains(j) && results[*j].survived.is_some())
            .collect();
        if !asked.is_empty() {
            let revision = report::short_revision(options.since.as_deref().unwrap_or_default());
            session.note(&format!(
                "running {} surviving mutants against the tests as they were at {revision}",
                asked.len()
            ));
            if let Some(earlier) = build_earlier_sources() {
                let attempted = (|| -> Result<Option<Vec<JobResult>>> {
                    let earlier_session = match precheck_earlier(&earlier)? {
                        Ok(earlier_session) => earlier_session,
                        Err(reason) => {
                            weakened_skip_reason = Some(reason);
                            return Ok(None);
                        }
                    };
                    let against_all: Vec<Job> = asked
                        .iter()
                        .map(|job| Job {
                            site: jobs[*job].site,
                            mutation: jobs[*job].mutation,
                            tests: (0..earlier_session.binaries.len())
                                .map(|bin| (bin, None))
                                .collect(),
                        })
                        .collect();
                    earlier_session
                        .run_jobs(&against_all, options.jobs, "mutants, earlier tests", None)
                        .map(Some)
                })();
                restore_current_after_earlier(&earlier, &mut report.interrupted)?;
                match attempted {
                    Ok(Some(again)) => {
                        for (job, result) in asked.iter().zip(again) {
                            report.timeout_rechecks.include(&result);
                            let verdict = if result.unable || result.unconfirmed_timeout {
                                EarlierVerdict::Unknown
                            } else if result.survived.is_none() {
                                compared_earlier_jobs.insert(*job);
                                EarlierVerdict::Killed
                            } else {
                                compared_earlier_jobs.insert(*job);
                                EarlierVerdict::Survived
                            };
                            earlier_verdict.insert(*job, verdict);
                        }
                    }
                    Ok(None) => {
                        for job in &asked {
                            earlier_verdict.insert(*job, EarlierVerdict::Unknown);
                        }
                    }
                    Err(err)
                        if crate::interrupt::is_interrupted()
                            || crate::interrupt::is_interrupted_err(&err) =>
                    {
                        report.interrupted = true;
                        for job in &asked {
                            earlier_verdict.insert(*job, EarlierVerdict::Unknown);
                        }
                    }
                    Err(err) => return Err(err),
                }
            } else {
                session.note(
                    "not all changed test files could be restored as they were: skipping weakened-test checks",
                );
                weakened_skip_reason = Some(if has_production_changes {
                    report::WeakenedSkipReason::IncompatiblePreviousTests
                } else {
                    report::WeakenedSkipReason::PreviousTestsFailed
                });
                for job in &asked {
                    earlier_verdict.insert(*job, EarlierVerdict::Unknown);
                }
            }
            if crate::interrupt::is_interrupted() {
                report.interrupted = true;
            }
        }
    }

    // With `--rebuild`, what a probe could not evaluate is tried from the source (7b):
    // each mutant of the source that stands for a probe that was not evaluated and for
    // none that was. The probes that were evaluated keep their verdicts and findings;
    // a mutant of the source like one of them would count the same mutant twice. A
    // negated comparison that no mutant of the source stands for is written out, as the
    // audit does. A probe that nothing stands for stays not evaluated. Decided here,
    // where it is counted, and only if the run goes on to 7b.
    let retry_from_source = options.rebuild && !report.interrupted;
    let mut retried_mutants: BTreeMap<u32, Vec<instrument::SourceMutant>> = BTreeMap::new();
    let mut replaced_jobs: BTreeSet<usize> = BTreeSet::new();
    if retry_from_source {
        let unable = |j: usize| results[j].unable || results[j].unconfirmed_timeout;
        for file in &files {
            for site in file.sites.iter().filter(|site| !beyond.contains(&site.id)) {
                let site_jobs = jobs_for_site(&jobs, site.id);
                if !site_jobs.clone().any(unable) {
                    continue;
                }
                let integers = session.binaries.iter().all(|bin| {
                    let seen = bin.trace.merged(site.id);
                    !seen.reached() || seen.valued()
                });
                let mut mutants = source_mutants(file, site, true);
                if let SiteKind::Cmp { .. } = &site.kind
                    && site_jobs
                        .clone()
                        .any(|j| jobs[j].mutation == Mutation::Negate)
                    && !mutants.iter().any(|mutant| {
                        mutations_like(site, mutant, integers).contains(&Mutation::Negate)
                    })
                {
                    mutants.push(instrument::SourceMutant {
                        start: site.start,
                        end: site.end,
                        replacement: format!("!({})", site.text),
                        what: match &site.kind {
                            SiteKind::Cmp { op, .. } => op.symbol().to_string(),
                            _ => unreachable!(),
                        },
                        into: "!".to_string(),
                    });
                }
                let mut kept = vec![];
                for mutant in mutants {
                    let like = mutations_like(site, &mutant, integers);
                    let standing_for: Vec<usize> = site_jobs
                        .clone()
                        .filter(|&j| like.contains(&jobs[j].mutation))
                        .collect();
                    if standing_for.iter().any(|&j| unable(j))
                        && !standing_for.iter().any(|&j| !unable(j))
                    {
                        replaced_jobs.extend(standing_for);
                        kept.push(mutant);
                    }
                }
                retried_mutants.insert(site.id, kept);
            }
        }
    }
    let scoped_pre_job_not_evaluated = not_evaluated
        .iter()
        .filter(|id| !beyond.contains(id))
        .count();
    let beyond_pre_job_not_evaluated = not_evaluated.len() - scoped_pre_job_not_evaluated;
    let active_beyond_pre_job_not_evaluated = not_evaluated
        .iter()
        .filter(|id| active_beyond_sites.contains(id))
        .count();
    let effective_beyond_pre_job_not_evaluated = if weakened_narrowed {
        narrowed_out_mutants +=
            beyond_pre_job_not_evaluated.saturating_sub(active_beyond_pre_job_not_evaluated);
        active_beyond_pre_job_not_evaluated
    } else {
        beyond_pre_job_not_evaluated
    };
    let executed_jobs = jobs.len().saturating_sub(skipped_beyond_jobs.len());
    let unable = results
        .iter()
        .enumerate()
        .filter(|(j, r)| !skipped_beyond_jobs.contains(j) && (r.unable || r.unconfirmed_timeout))
        .count();
    not_evaluated.extend(
        jobs.iter()
            .enumerate()
            .zip(&results)
            .filter(|((j, _), result)| {
                !skipped_beyond_jobs.contains(j) && (result.unable || result.unconfirmed_timeout)
            })
            .map(|((_, job), _)| job.site),
    );
    if !retry_from_source {
        report.mutants_not_evaluated =
            scoped_pre_job_not_evaluated + effective_beyond_pre_job_not_evaluated + unable;
    } else {
        let beyond_unable = jobs
            .iter()
            .enumerate()
            .zip(&results)
            .filter(|((j, job), r)| {
                beyond.contains(&job.site)
                    && !skipped_beyond_jobs.contains(j)
                    && (r.unable || r.unconfirmed_timeout)
            })
            .count();
        // The probes that no mutant of the source stands for are not tried again.
        let not_retried = jobs
            .iter()
            .enumerate()
            .zip(&results)
            .filter(|((j, job), r)| {
                !beyond.contains(&job.site)
                    && !skipped_beyond_jobs.contains(j)
                    && !replaced_jobs.contains(j)
                    && (r.unable || r.unconfirmed_timeout)
            })
            .count();
        report.mutants_not_evaluated =
            effective_beyond_pre_job_not_evaluated + beyond_unable + not_retried;
    }
    // A source replacement owns the final verdict, including any further SIGKILL.
    report.external_sigkills = results
        .iter()
        .enumerate()
        .filter(|(j, result)| {
            result.external_kill && !skipped_beyond_jobs.contains(j) && !replaced_jobs.contains(j)
        })
        .count();
    report.mutants_run = executed_jobs - unable;
    report.mutants_killed = results
        .iter()
        .enumerate()
        .filter(|(j, r)| !skipped_beyond_jobs.contains(j) && r.survived.is_none())
        .count()
        - unable;
    report.mutants_survived = report.mutants_run - report.mutants_killed;
    report.mutants_timed_out = results
        .iter()
        .enumerate()
        .filter(|(j, r)| !skipped_beyond_jobs.contains(j) && r.timed_out && !r.unconfirmed_timeout)
        .count();

    speed_hint(probe_elapsed, report.mutants_timed_out);
    if !beyond.is_empty() {
        let mut beyond_evaluated = 0usize;
        let mut beyond_killed = 0usize;
        let mut beyond_incomplete = effective_beyond_pre_job_not_evaluated;
        let mut beyond_pending_cmp = 0usize;
        let mut beyond_not_eval = capped_beyond_count;
        for (pos, slot) in beyond_slots.iter().enumerate() {
            let orig = beyond_order[pos];
            if slot.is_none() {
                beyond_not_eval += 1;
                continue;
            }
            let r = &results[orig];
            if r.unable || r.unconfirmed_timeout {
                beyond_incomplete += 1;
            } else {
                beyond_evaluated += 1;
                if r.survived.is_none() {
                    beyond_killed += 1;
                } else if (report.interrupted || weakened_skip_reason.is_none())
                    && !redundant_beyond_jobs.contains(&orig)
                    && !compared_earlier_jobs.contains(&orig)
                {
                    beyond_pending_cmp += 1;
                }
            }
        }
        if weakened_capped && weakened_skip_reason.is_none() {
            weakened_skip_reason = Some(report::WeakenedSkipReason::Capped);
        }
        report.weakened_checks = Some(report::WeakenedChecks {
            sites: effective_beyond_sites,
            evaluated: beyond_evaluated,
            killed: beyond_killed,
            weakened: 0,
            suppressed: 0,
            incomplete: beyond_incomplete,
            pending_comparison: beyond_pending_cmp,
            not_evaluated: beyond_not_eval,
            skipped_reason: weakened_skip_reason,
            narrowed_to_changed_fns: weakened_narrowed,
            narrowed_out_sites,
            narrowed_out_mutants,
        });
    }

    // Parallel to `report.findings`: `(executed_surviving_mutants, is_weakened)`.
    let mut finding_run_survivors: Vec<(usize, bool)> = vec![];
    // Killed mutant counts per `(file, line, column, finding_kind)` for `// tmt:ignore` warnings.
    let mut killed_by_loc: BTreeMap<(String, usize, usize, &'static str), usize> = BTreeMap::new();
    let mut witness_evaluated_lines: BTreeSet<(String, usize)> = BTreeSet::new();

    // Expressions known to be constant in the tests: comparisons with a confirmed
    // one-sided gap or that cannot differ at all, and `&&` / `||` with a single value.
    let confirmed = |w: &SiteWork| {
        w.gaps.iter().all(|(_, confirm, _)| {
            confirm
                .iter()
                .all(|j| !skipped_beyond_jobs.contains(j) && results[*j].survived.is_some())
        })
    };
    let beyond_emitted = |w: &SiteWork| {
        w.gaps.iter().any(|(_, confirm, _)| {
            confirm
                .iter()
                .all(|j| !skipped_beyond_jobs.contains(j) && results[*j].survived.is_some())
                && confirm
                    .iter()
                    .any(|j| earlier_verdict.get(j) == Some(&EarlierVerdict::Killed))
        })
    };
    let constants: BTreeSet<(&str, usize, usize)> = site_work
        .iter()
        .filter(|w| {
            w.cannot_differ
                || (w.constant
                    && confirmed(w)
                    && (!beyond.contains(&w.site.id) || beyond_emitted(w)))
        })
        .map(|w| (w.file, w.site.start, w.site.end))
        .collect();
    for item in &site_work {
        let at = report::location(item.file, item.site);
        for (finding, confirm, constant_expr) in &item.gaps {
            // Already said by the site of the expression itself (or, for a comparison that
            // cannot differ, not worth saying at all).
            let repeats = constant_expr
                .is_some_and(|(start, end)| constants.contains(&(item.file, start, end)));
            let survived_count = confirm
                .iter()
                .filter(|j| !skipped_beyond_jobs.contains(j) && results[**j].survived.is_some())
                .count();
            if beyond.contains(&item.site.id) {
                let evaluated_confirm: Vec<usize> = confirm
                    .iter()
                    .copied()
                    .filter(|j| !skipped_beyond_jobs.contains(j))
                    .collect();
                if evaluated_confirm.is_empty() {
                    report.survivor_breakdown.unchanged_not_compared += survived_count;
                    continue;
                }
                // Said only when the tests found it out before their change.
                // When a cap dropped some sibling confirm mutants, still emit the weakened
                // finding for any retained confirm mutant(s) already proven killed by earlier tests.
                let confirmed = evaluated_confirm
                    .iter()
                    .all(|j| results[*j].survived.is_some());
                let killed_before = evaluated_confirm
                    .iter()
                    .any(|j| earlier_verdict.get(j) == Some(&EarlierVerdict::Killed));
                if confirmed && !repeats && killed_before {
                    let mut killed_by_old_count = 0usize;
                    let mut survived_old_count = 0usize;
                    let mut unknown_old_count = 0usize;
                    let mut killed_descriptions = Vec::new();
                    for job in &evaluated_confirm {
                        match earlier_verdict.get(job) {
                            Some(EarlierVerdict::Killed) => {
                                killed_by_old_count += 1;
                                killed_descriptions
                                    .push(session.describe(item.site, jobs[*job].mutation));
                            }
                            Some(EarlierVerdict::Survived) => {
                                survived_old_count += 1;
                            }
                            Some(EarlierVerdict::Unknown) | None => {
                                unknown_old_count += 1;
                            }
                        }
                    }
                    report.survivor_breakdown.preexisting_unchanged += survived_old_count;
                    report.survivor_breakdown.unchanged_not_compared += unknown_old_count;
                    report::distinct(&mut killed_descriptions);
                    let mut emitted = finding.clone();
                    if killed_by_old_count < confirm.len()
                        && let Finding::InputGap {
                            ref mut survivors,
                            ref mut survivor_count,
                            ..
                        } = emitted
                    {
                        *survivors = killed_descriptions;
                        *survivor_count = killed_by_old_count as u128;
                    }
                    report.findings.push(emitted);
                    finding_run_survivors.push((killed_by_old_count, true));
                } else if !confirmed {
                    report.survivor_breakdown.unconfirmed_gap += survived_count;
                } else if repeats {
                    report.survivor_breakdown.redundant_constant += survived_count;
                } else {
                    for job in &evaluated_confirm {
                        if results[*job].survived.is_some() {
                            if earlier_verdict.get(job) == Some(&EarlierVerdict::Survived) {
                                report.survivor_breakdown.preexisting_unchanged += 1;
                            } else {
                                report.survivor_breakdown.unchanged_not_compared += 1;
                            }
                        }
                    }
                }
                continue;
            }
            match Prediction::of(confirm.iter().map(|j| &results[*j])) {
                Prediction::Refuted => {
                    report.unstable.push(at.clone());
                    report.survivor_breakdown.unconfirmed_gap += survived_count;
                }
                Prediction::Confirmed if !repeats => {
                    report.findings.push(finding.clone());
                    finding_run_survivors.push((survived_count, false));
                }
                Prediction::Confirmed => {
                    report.survivor_breakdown.redundant_constant += survived_count;
                }
                // Not evaluated (counted above), or said elsewhere.
                Prediction::Unknown => {
                    report.survivor_breakdown.unconfirmed_gap += survived_count;
                }
            }
        }
        // A body that is one expression, constant in the tests: replacing the body by
        // that constant was said at the expression (or cannot be told apart at all).
        if let SiteKind::Body {
            sole_expr: Some((start, end)),
            ..
        } = item.site.kind
            && constants.contains(&(item.file, start, end))
        {
            report.survivor_breakdown.redundant_constant += item
                .runs
                .iter()
                .filter(|(_, job)| {
                    !skipped_beyond_jobs.contains(job) && results[*job].survived.is_some()
                })
                .count();
            continue;
        }
        let mut survivors = vec![];
        let mut passing_tests = BTreeSet::new();
        for (mutation, job) in &item.runs {
            if skipped_beyond_jobs.contains(job) {
                continue;
            }
            let res = &results[*job];
            if !res.unable && !res.unconfirmed_timeout && res.survived.is_none() {
                *killed_by_loc
                    .entry((
                        item.file.to_string(),
                        item.site.line,
                        item.site.column,
                        "assertion_gap",
                    ))
                    .or_insert(0) += 1;
            }
            if let Some(tests) = &res.survived {
                if *mutation == Mutation::LogicSwap && item.redundant_logic_swap {
                    report.survivor_breakdown.redundant_constant += 1;
                    continue;
                }
                if beyond.contains(&item.site.id) {
                    match earlier_verdict.get(job) {
                        Some(EarlierVerdict::Killed) => {}
                        Some(EarlierVerdict::Survived) => {
                            report.survivor_breakdown.preexisting_unchanged += 1;
                            continue;
                        }
                        Some(EarlierVerdict::Unknown) | None => {
                            report.survivor_breakdown.unchanged_not_compared += 1;
                            continue;
                        }
                    }
                }
                survivors.push(session.names_of(item.site, *mutation));
                passing_tests.extend(tests.iter().cloned());
            }
        }
        if !survivors.is_empty() {
            // The first survivor is traced below to see what it changes.
            let first = item.runs.iter().find(|(mutation, job)| {
                !(*mutation == Mutation::LogicSwap && item.redundant_logic_swap)
                    && results[*job].survived.is_some()
                    && (!beyond.contains(&item.site.id)
                        || earlier_verdict.get(job) == Some(&EarlierVerdict::Killed))
            });
            let is_weak = beyond.contains(&item.site.id);
            effect_jobs.push((report.findings.len(), first.expect("a survivor").1));
            finding_run_survivors.push((survivors.len(), is_weak));
            let mut at = at;
            let survivors = report::name_survivors(&mut at, survivors);
            report.findings.push(Finding::AssertionGap {
                at,
                survivors,
                tests: passing_tests.into_iter().collect(),
                effects: vec![],
                effects_of: None,
                effects_missing: None,
                witness: None,
                likely_equivalent: None,
            });
        }
    }

    // 7. What do the surviving mutants change in the tests that let them through?
    clock.enter(Stage::Effects);
    if !report.interrupted && options.effects && !effect_jobs.is_empty() {
        match run_effects_phase(
            &session,
            &files,
            &jobs,
            &effect_jobs,
            &scratch,
            options.jobs,
            options.effects_budget,
            &mut report.findings,
        ) {
            Ok(()) => {}
            Err(err)
                if crate::interrupt::is_interrupted()
                    || crate::interrupt::is_interrupted_err(&err) =>
            {
                report.interrupted = true;
            }
            Err(err) => return Err(err),
        }
        if crate::interrupt::is_interrupted() {
            report.interrupted = true;
        }
    }

    clock.enter(Stage::SourceMutants);
    // 7b. What a probe cannot be put in is mutated in the source, built and run: code in
    // a `const fn`, and the sites whose probe did not compile.
    // The last of the four: for an audit, the job that ran the same mutant as a probe.
    let mut built: Vec<(&SourceFile, &Site, instrument::SourceMutant, Option<usize>)> = vec![];
    let build_regular_mutants = options.rebuild || options.source_only;
    let mut index = 0;
    for file in &files {
        // Tried again as the source says them: what did not compile as a probe, and
        // what a probe could not be (a range that ends at the top of its type).
        // Not with `--rebuild` once they were counted as not evaluated (an interrupted run).
        // An interrupted run with `--rebuild` tries nothing again: the mutants of a site
        // whose probe did not compile (it has no jobs, so nothing counted them) are not
        // evaluated either.
        if options.rebuild && !retry_from_source {
            report.mutants_not_evaluated += file
                .sites
                .iter()
                .filter(|site| {
                    !beyond.contains(&site.id)
                        && disabled.contains(&site.id)
                        && !not_evaluated.contains(&site.id)
                        && !unviable_body(site, &exact)
                })
                .map(|site| source_mutants(file, site, true).len())
                .sum::<usize>();
        }
        let retried = file.sites.iter().filter(|site| {
            (retry_from_source || !options.rebuild)
                && !beyond.contains(&site.id)
                && ((disabled.contains(&site.id) && !unviable_body(site, &exact))
                    || not_evaluated.contains(&site.id))
        });
        // A site without probes is built whole. Its id is not one of the probed sites'
        // (those were numbered again once it was set apart), so it is never looked up
        // among what is tried again.
        let whole = file.rebuild_sites.iter().map(|site| (site, false));
        for (site, probed) in whole.chain(retried.map(|site| (site, true))) {
            // A site with probes: only what stands for those not evaluated.
            let mutants = match retried_mutants.get(&site.id).filter(|_| probed) {
                Some(kept) => kept.clone(),
                None => source_mutants(file, site, true),
            };
            if build_regular_mutants {
                built.extend(mutants.into_iter().filter_map(|mutant| {
                    let selected = in_shard(index);
                    index += 1;
                    selected.then_some((file, site, mutant, None))
                }));
            } else if left_out.has_no_mutant(file, (site.start, site.end)) {
                report.mutants_not_evaluated += mutants.len();
                report.mutants_not_compiled += mutants.len();
            } else {
                report.mutants_not_built += mutants.len();
            }
        }
    }
    if !build_regular_mutants {
        let without_mutant = unbuilt_witness_candidates
            .iter()
            .filter(|candidate| !candidate.existing)
            .filter(|candidate| {
                files
                    .iter()
                    .find(|file| file.path == candidate.file)
                    .is_some_and(|file| {
                        (candidate.edits.iter()).any(|edit| {
                            left_out.has_no_mutant(file, (edit.span.start, edit.span.end))
                        })
                    })
            })
            .count();
        report.mutants_not_evaluated += without_mutant;
        report.mutants_not_compiled += without_mutant;
        report.mutants_not_built += not_built_witnesses - without_mutant;
    }
    // An audit also builds some of the mutants that were run as probes, from the source
    // as a person would write them, to see whether a probe and the real thing agree.
    if !report.interrupted
        && let (Some(wanted), Some(audit)) = (options.audit, report.audit.as_mut())
    {
        let mut twins = vec![];
        for file in &files {
            for site in file.sites.iter().filter(|s| !disabled.contains(&s.id)) {
                // Only integers are known to always have an order.
                let integers = session.binaries.iter().all(|bin| {
                    let seen = bin.trace.merged(site.id);
                    !seen.reached() || seen.valued()
                });
                let candidates = jobs_for_site(&jobs, site.id);
                let job_of = |mutation: Mutation| {
                    candidates.clone().find(|&index| {
                        !skipped_beyond_jobs.contains(&index) && jobs[index].mutation == mutation
                    })
                };
                let mut compared = vec![];
                let mut mutants = instrument::source_mutants_in(site, alloc_path.as_deref());
                instrument::keep_line_ends(&file.original, &mut mutants);
                for mutant in mutants {
                    // The first of the mutations that are this change and that was run.
                    let job = mutations_like(site, &mutant, integers)
                        .into_iter()
                        .find_map(job_of);
                    if let Some(job) = job {
                        compared.push(job);
                        twins.push((file, site, mutant, Some(job)));
                    }
                }
                // A negated comparison that no mutant of the source stands for (on
                // floats `<` is not "not `>=`") is compared with the negation written out.
                if let (SiteKind::Cmp { op, .. }, Some(job)) =
                    (&site.kind, job_of(Mutation::Negate))
                    && !compared.contains(&job)
                {
                    let negated = instrument::SourceMutant {
                        start: site.start,
                        end: site.end,
                        replacement: format!("!({})", site.text),
                        what: op.symbol().to_string(),
                        into: "!".to_string(),
                    };
                    twins.push((file, site, negated, Some(job)));
                }
            }
        }
        let chosen = spread(twins.len(), wanted);
        audit.rebuilt = chosen.len();
        let mut twins: Vec<Option<_>> = twins.into_iter().map(Some).collect();
        built.extend(chosen.into_iter().filter_map(|nth| twins[nth].take()));
    }
    let mut by_speed: Vec<&TestBinary> = session.binaries.iter().collect();
    by_speed.sort_by_key(|bin| bin.baseline);
    // A root replacement removes all of its probes. Other files may still use the runtime.
    let root_mutant_suffix = if files.iter().any(|file| {
        file.path != root_file
            && file
                .rendered
                .as_ref()
                .is_some_and(|rendered| rendered.text != file.original)
    }) {
        root_suffix.as_str()
    } else {
        ""
    };
    if !built.is_empty() && report.interrupted {
        report.mutants_not_evaluated += built
            .iter()
            .filter(|(_, _, _, twin)| twin.is_none())
            .count();
        if let Some(audit) = report.audit.as_mut() {
            audit.not_compared += built
                .iter()
                .filter(|(_, _, _, twin)| twin.is_some())
                .count();
        }
    } else if !built.is_empty() {
        if options.timeout_seconds.is_some()
            && built
                .iter()
                .any(|(file, _, _, _)| built_sources.contains(file))
        {
            for bin in &by_speed {
                bin.warn_timeout_conflict(None);
            }
        }
        let mut source_cp_index: Vec<Option<usize>> = vec![None; built.len()];
        // The outcome and compiler summary must be recovered together.
        type SourceVerdict = (Option<Outcome>, Option<String>);
        let source_checkpoint = if checkpoint.is_some() {
            let mut keys = Vec::new();
            for (idx, (file, _, mutation, twin)) in built.iter().enumerate() {
                // Audit source-build comparison twins always run live and never reuse or
                // record checkpoint entries.
                if twin.is_some() {
                    continue;
                }
                source_cp_index[idx] = Some(keys.len());
                keys.push(serde_json::to_string(&(
                    &file.display,
                    mutation.start,
                    mutation.end,
                    &mutation.replacement,
                    twin,
                ))?);
            }
            if keys.is_empty() {
                None
            } else {
                phase("source", keys)?
            }
        } else {
            None
        };
        // The mutants of code that this build leaves out: there is nothing to run for them.
        // They are not counted among those that are.
        let not_compiled: Vec<bool> = built
            .iter()
            .map(|(file, site, _, _)| left_out.has_no_mutant(file, (site.start, site.end)))
            .collect();
        let to_run = not_compiled.iter().filter(|left_out| !**left_out).count();
        let mut cache = Vec::with_capacity(built.len());
        let mut live = Vec::new();
        for (index, &ci) in source_cp_index.iter().enumerate() {
            let cached = match (source_checkpoint.as_ref(), ci) {
                (Some(phase), Some(ci)) => phase.get::<SourceVerdict>(ci)?,
                _ => None,
            };
            if cached.is_none() && !not_compiled[index] {
                live.push(index);
            }
            cache.push(cached);
        }
        let remaining = live.len();
        let workers = if build_regular_mutants {
            source_worker_count(remaining, options.jobs)
        } else {
            1
        };
        if options.progress
            && let Some(msg) = progress::format_initial_estimate(
                true,
                "source mutant(s)",
                remaining,
                workers,
                baseline_build,
                baseline_test,
                source_work(remaining).source_parallelism(workers),
            )
        {
            session.note(&msg);
        }
        let instrumented = |file: &SourceFile, text: &str, suffix: &str| {
            if file.path == root_file {
                format!("{text}{suffix}")
            } else {
                format!("{text}{}", bin_suffix(file))
            }
        };
        // All tests are run against each of them; the quick ones first, since one
        // failure is enough.
        let mut error_expr_stats: BTreeMap<String, (usize, usize, Option<String>)> =
            BTreeMap::new();
        let mut survivors: Vec<(report::Location, Vec<String>)> = vec![];
        let mut killed_audit_jobs = BTreeSet::new();
        let lib_exe = (by_speed.len() > 1
            && (!selection.has_target_filters() || target_flags.is_some())
            && test_packages.len() == 1
            && root_target.test_build_arg() == Some(("--lib", None)))
        .then_some(source_lib_exe)
        .flatten();
        let lib_slots: Vec<_> = by_speed
            .iter()
            .enumerate()
            .filter_map(|(i, bin)| {
                (lib_exe.is_some() && bin.runner.executable() == lib_exe.as_deref()).then_some(i)
            })
            .collect();
        type Attempt = (SourceVerdict, Option<String>);
        type Compile<'a> = dyn Fn(CompileMode, Duration) -> Result<std::process::Output> + 'a;
        let evaluate = |index: usize,
                        state: &WorkCopy,
                        changed: &ChangedSources<'_>,
                        bins: &[&TestBinary],
                        sharing: usize,
                        compile: &Compile<'_>|
         -> Result<Attempt> {
            let (file, _, mutant, _) = &built[index];
            let relocate = |path: &Path| -> Result<PathBuf> {
                Ok(state.copy_root.join(path.strip_prefix(&copy)?))
            };
            let path = relocate(&file.path)?;
            let owners = file
                .compiled_by
                .iter()
                .map(|p| relocate(p))
                .collect::<Result<BTreeSet<_>>>()?;
            let mutated = format!(
                "{}{}{}",
                &file.original[..mutant.start],
                mutant.replacement,
                &file.original[mutant.end..]
            );
            let rendered = file.rendered.as_ref().expect("rendered before building");
            let write = |text: &str, suffix: &str| {
                changed.write(
                    state,
                    &path,
                    &owners,
                    true,
                    &instrumented(file, text, suffix),
                )
            };
            let mut restore = || write(&rendered.text, &root_suffix);
            let mut mutate = || write(&mutated, root_mutant_suffix);
            let attempt = (|| {
                mutate()?;
                let run = |bins: &[&TestBinary]| run_source_tests(bins, sharing);
                let mut confirmed = None;
                let mut full = || {
                    changed.build_confirming(
                        true,
                        |limit| compile(CompileMode::Full, limit),
                        &mut restore,
                        &mut mutate,
                        &mut confirmed,
                    )
                };
                // A fast-path refusal without a rustc code may come from the
                // environment. Let the full build confirm it on unchanged source.
                let needs_confirmation = |status: &SourceBuild, out: &std::process::Output| {
                    *status == SourceBuild::Refused
                        && uncoded_refusal(out, Some(&state.copy_root)).is_some()
                };
                let mut killed = false;
                let (status, output) = if !lib_slots.is_empty()
                    && lib_slots.len() < by_speed.len()
                    && built_sources.root_compiles(&root_file, &file.path)
                    && changed.can_build_library(&relocate(&root_file)?)
                {
                    let partial =
                        changed.build_library(|limit| compile(CompileMode::Lib, limit))?;
                    if let (SourceBuild::Built, Some(out)) = &partial {
                        let parsed = parse_build_output(
                            &String::from_utf8_lossy(&out.stdout),
                            &[&package.name],
                        );
                        let exe =
                            root_test_exe(&parsed).context("missing library test executable")?;
                        let lib: Vec<_> = lib_slots
                            .iter()
                            .map(|&i| bins[i].with_executable(exe.clone()))
                            .collect();
                        match run(&lib.iter().collect::<Vec<_>>())? {
                            Outcome::Fail => {
                                // Integration tests and benches need ordinary binaries.
                                // Only explicitly selected bin/example harnesses need CheckTest.
                                killed = true;
                                let check = || {
                                    if !needs_test_profile || needs_bins {
                                        let out =
                                            compile(CompileMode::Check, changed.build_limit())?;
                                        if !needs_test_profile || !out.status.success() {
                                            return Ok(out);
                                        }
                                    }
                                    compile(CompileMode::CheckTest, changed.build_limit())
                                };
                                match check() {
                                    Ok(out) => {
                                        let status = source_build(&out, Some(&state.copy_root));
                                        if (check_may_be_broader && !out.status.success())
                                            || needs_confirmation(&status, &out)
                                        {
                                            full()?
                                        } else {
                                            (status, Some(out))
                                        }
                                    }
                                    Err(e)
                                        if build_timed_out(&e).is_some()
                                            || runner::output_kept_open(&e).is_some() =>
                                    {
                                        (SourceBuild::Failed(e.to_string()), None)
                                    }
                                    Err(e) => return Err(e),
                                }
                            }
                            other
                            @ (Outcome::Timeout | Outcome::Unable | Outcome::ExternalKill) => {
                                return Ok(((Some(other), None), None));
                            }
                            Outcome::Pass => full()?,
                        }
                    } else if partial
                        .1
                        .as_ref()
                        .is_some_and(|out| needs_confirmation(&partial.0, out))
                    {
                        full()?
                    } else {
                        partial
                    }
                } else {
                    full()?
                };
                Ok(match status {
                    SourceBuild::Built if killed => ((Some(Outcome::Fail), None), None),
                    SourceBuild::Built if sharing > 1 => {
                        let out = output.context("missing worker build output")?;
                        let names: Vec<_> = test_packages.iter().map(|p| p.name.as_str()).collect();
                        let parsed =
                            parse_build_output(&String::from_utf8_lossy(&out.stdout), &names);
                        let actual = bins
                            .iter()
                            .zip(&by_speed)
                            .map(|(bin, original)| -> Result<_> {
                                let Some(path) = original.runner.executable() else {
                                    return Ok(bin.with_executable(PathBuf::new()));
                                };
                                let (name, _, owner, kind) = build
                                    .test_binaries
                                    .iter()
                                    .find(|(_, exe, _, _)| {
                                        comparable_path(exe) == comparable_path(path)
                                    })
                                    .context("unknown original test executable")?;
                                let (_, exe, _, _) = parsed
                                    .test_binaries
                                    .iter()
                                    .find(|(n, _, o, k)| n == name && o == owner && k == kind)
                                    .context("missing rebuilt worker test executable")?;
                                Ok(bin.with_executable(exe.clone()))
                            })
                            .collect::<Result<Vec<_>>>()?;
                        ((Some(run(&actual.iter().collect::<Vec<_>>())?), None), None)
                    }
                    SourceBuild::Built => ((Some(run(bins)?), None), None),
                    SourceBuild::Refused => {
                        let diagnostic = output.and_then(|out| {
                            parse_build_output(&String::from_utf8_lossy(&out.stdout), &[])
                                .refusal_summary(&state.copy_root, confirmed.as_ref())
                        });
                        ((None, diagnostic), None)
                    }
                    SourceBuild::Failed(why) => ((Some(Outcome::Unable), None), Some(why)),
                })
            })();
            restore()?;
            attempt
        };
        let run_sources = |progress: &progress::Progress| -> Result<()> {
            for (index, cached) in cache.iter().enumerate() {
                if !not_compiled[index]
                    && let Some((outcome, _)) = cached
                {
                    progress
                        .complete_cached(outcome.map_or(progress::Outcome::Unviable, Into::into));
                }
            }
            let record = |index: usize, (verdict, _): &Attempt| -> Result<()> {
                // Only final, established verdicts can be reused on resume.
                if let (Some(phase), Some(ci)) =
                    (source_checkpoint.as_ref(), source_cp_index[index])
                    && !matches!(verdict.0, Some(Outcome::Unable | Outcome::ExternalKill))
                {
                    phase.record(ci, verdict)?;
                }
                progress.complete(verdict.0.map_or(progress::Outcome::Unviable, Into::into));
                Ok(())
            };
            let mut consume = |next: &mut dyn FnMut(usize) -> Result<Attempt>| -> Result<()> {
                for (index, (file, site, mutant, twin)) in built.iter().enumerate() {
                    let cp_idx = source_cp_index[index];
                    let cached = cache[index].take();
                    let was_cached = cached.is_some();
                    if not_compiled[index] {
                        if let (Some(phase), Some(ci)) = (source_checkpoint.as_ref(), cp_idx)
                            && cached.is_none()
                        {
                            phase.record(ci, &(Some(Outcome::Unable), None::<String>))?;
                        }
                        if twin.is_none() {
                            report.mutants_not_evaluated += 1;
                            report.mutants_not_compiled += 1;
                            if places_left_out.insert((&file.path, site.start, site.end)) {
                                report.skipped.push(site_left_out(&left_out, file, site));
                            }
                        } else if let Some(audit) = report.audit.as_mut() {
                            audit.not_compared += 1;
                        }
                        continue;
                    }
                    let matched_error_expr = match &site.kind {
                        SiteKind::Body { value, .. } => error_values
                            .iter()
                            .find(|expr| *value == **expr || *value == format!("Err({expr})"))
                            .copied(),
                        _ => None,
                    };
                    let (outcome, refusal_diag) = if let Some(verdict) = cached {
                        verdict
                    } else {
                        let ((outcome, refusal_diag), failure) = match next(index) {
                            Ok(result) => result,
                            Err(err)
                                if crate::interrupt::is_interrupted()
                                    || crate::interrupt::is_interrupted_err(&err) =>
                            {
                                // Later slots may already be complete and durable.
                                report.interrupted = true;
                                if twin.is_none() {
                                    report.mutants_not_evaluated += 1;
                                } else if let Some(audit) = report.audit.as_mut() {
                                    audit.not_compared += 1;
                                }
                                continue;
                            }
                            Err(err) => return Err(err),
                        };
                        if let Some(why) = failure {
                            failed_builds.set(failed_builds.get() + 1);
                            session.note(&format!("a build failed without the compiler refusing the code; its mutant is not evaluated: {why}"));
                        }
                        (outcome, refusal_diag)
                    };
                    if let Some(expr) = matched_error_expr {
                        let entry = error_expr_stats.entry(expr.to_string()).or_default();
                        match outcome {
                            None => {
                                entry.1 += 1;
                                if entry.2.is_none() {
                                    entry.2 = refusal_diag
                                        .as_ref()
                                        .map(|d| format!("{}:{}: {d}", file.display, site.line));
                                }
                            }
                            Some(Outcome::Unable | Outcome::ExternalKill) => {}
                            Some(_) => {
                                entry.0 += 1;
                            }
                        }
                    }
                    if let Some(job) = twin {
                        // Only compared: the probe's run is the one that is counted and reported.
                        let as_probe = results[*job].survived.is_some();
                        let Some(audit) = report.audit.as_mut() else {
                            continue;
                        };
                        // What does not build, what could not be evaluated, and an unconfirmed
                        // parallel timeout say nothing about agreement between probe and source.
                        if outcome == Some(Outcome::ExternalKill)
                            && !results[*job].external_kill
                            && killed_audit_jobs.insert(*job)
                        {
                            report.external_sigkills += 1;
                        }
                        match audit_source_comparison(&results[*job], outcome) {
                            Some(disagrees) => {
                                audit.compared += 1;
                                if disagrees {
                                    let verdict =
                                        |passes: bool| if passes { "passes" } else { "fails" };
                                    audit.source_disagreements.push(report::SourceDisagreement {
                                        at: report::location(&file.display, site),
                                        mutant: report::describe(site, mutation_of(site, mutant)),
                                        as_probe: verdict(as_probe).to_string(),
                                        built: verdict(!as_probe).to_string(),
                                    });
                                }
                            }
                            None => audit.not_compared += 1,
                        }
                        continue;
                    }
                    match outcome {
                        None => {
                            report.unviable_mutants += 1;
                            report.unviable_edits.push(report::UnviableEdit {
                                edit: candidate_edit(
                                    file,
                                    mutant.start,
                                    mutant.end,
                                    mutant.replacement.clone(),
                                ),
                                diagnostic: refusal_diag,
                            });
                        }
                        Some(Outcome::Unable | Outcome::ExternalKill) => {
                            report.mutants_not_evaluated += 1;
                            report.external_sigkills +=
                                usize::from(outcome == Some(Outcome::ExternalKill));
                        }
                        Some(outcome) => {
                            if was_cached && let Some(phase) = source_checkpoint.as_ref() {
                                phase.mark_reused();
                            }
                            report.mutants_run += 1;
                            if outcome != Outcome::Pass {
                                report.mutants_killed += 1;
                                *killed_by_loc
                                    .entry((
                                        file.display.clone(),
                                        site.line,
                                        site.column,
                                        "survivor",
                                    ))
                                    .or_insert(0) += 1;
                            }
                            report.mutants_timed_out += (outcome == Outcome::Timeout) as usize;
                            report.mutants_survived += (outcome == Outcome::Pass) as usize;
                        }
                    }
                    let survived = outcome == Some(Outcome::Pass);
                    if survived {
                        let mut at = report::location(&file.display, site);
                        // All the values that a body is replaced by are one finding here.
                        if let SiteKind::Body { .. } = site.kind {
                            at.origin.site.clear();
                        }
                        // Nothing but the line ends of what was there.
                        let removed = mutant.replacement.trim().is_empty();
                        let text = match (&site.kind, removed) {
                            (SiteKind::Field { .. }, true) => {
                                format!(
                                    "without the field {}",
                                    report::code_span(&report::one_line(&site.text))
                                )
                            }
                            (
                                SiteKind::LiteralSet {
                                    receiver, argument, ..
                                },
                                true,
                            ) => format!(
                                "without {} in {}",
                                report::code_span(&report::one_line(&mutant.into)),
                                report::code_span(&format!(
                                    "{}.contains({})",
                                    report::one_line(receiver),
                                    report::one_line(argument)
                                ))
                            ),
                            _ => report::describe(site, mutation_of(site, mutant)),
                        };
                        match survivors.last_mut() {
                            Some((last, texts))
                                if last.same_place(&at) && last.origin.site == at.origin.site =>
                            {
                                texts.push(text)
                            }
                            _ => survivors.push((at, vec![text])),
                        }
                    }
                }
                Ok(())
            };
            let mut serial = |index| {
                crate::interrupt::check()?;
                let attempt = evaluate(
                    index,
                    &state,
                    &changed_sources,
                    &by_speed,
                    1,
                    &|mode, limit| {
                        if mode == CompileMode::Full {
                            build_test_binaries(false, Some(limit))
                        } else {
                            compile_tests(
                                &work,
                                &copy,
                                &build_target,
                                &lint_cap,
                                mode,
                                None,
                                false,
                                Some(limit),
                                &mut |_| {},
                            )
                        }
                    },
                )?;
                record(index, &attempt)?;
                Ok(attempt)
            };
            if workers == 1 {
                consume(&mut serial)?;
            } else {
                let parent = work_directory(&work, "source-workers")?;
                let src = work.join("src");
                let relative_copy = worker_relative(&copy, &src)?;
                let prepare = |slot: usize| -> Result<_> {
                    let dir = parent.join(slot.to_string());
                    clear_scratch(&dir)?;
                    fs::create_dir(&dir)?;
                    let cleanup = ScratchDir(dir.clone());
                    clone_dir_tree(&src, &dir.join("src"))?;
                    let target = dir.join("target");
                    let local = dir.join("src").join(&relative_copy);
                    copy_build_cache(&build_target, &target)?;
                    // Cargo may reuse integration tests with the parent's CARGO_BIN_EXE_*
                    // embedded when only the binary changes, and `clean -p` also removes
                    // binary/example artifacts that library tests may invoke. Clean target
                    // packages (keeping dependency artifacts) and rebuild once unmutated.
                    let mut clean = Command::new("cargo");
                    isolate_copy_command(&mut clean, &dir);
                    for lock in member_lock.iter().chain(target_lock.iter()) {
                        lock.retain_for(&mut clean);
                    }
                    clean
                        .arg("clean")
                        .args(package_flags(&test_package_specs, &local))
                        .args(options.cargo.locked.then_some("--locked"))
                        .current_dir(&local)
                        .env("CARGO_TARGET_DIR", &target)
                        .env("CARGO_BUILD_BUILD_DIR", &target);
                    let output = runner::output_within(&mut clean, Some(Duration::from_secs(120)))?;
                    if !output.status.success() {
                        bail!(
                            "cargo clean failed: {}",
                            String::from_utf8_lossy(&output.stderr)
                        );
                    }
                    let lint = LintCap::for_directory(&local);
                    let rebuild = compile_tests(
                        &dir,
                        &local,
                        &target,
                        &lint,
                        CompileMode::Full,
                        None,
                        false,
                        None,
                        &mut |_| {},
                    )?;
                    if !rebuild.status.success() {
                        bail!(
                            "worker initial build failed: {}",
                            String::from_utf8_lossy(&rebuild.stderr)
                        );
                    }
                    let bins = by_speed
                        .iter()
                        .map(|bin| source_worker_binary(bin, &src, &build_target, &dir))
                        .collect::<Result<Vec<_>>>()?;
                    Ok((cleanup, bins))
                };
                let prepared = match (0..workers).map(prepare).collect::<Result<Vec<_>>>() {
                    Ok(prepared) => prepared,
                    Err(error)
                        if crate::interrupt::is_interrupted()
                            || crate::interrupt::is_interrupted_err(&error) =>
                    {
                        return consume(&mut serial);
                    }
                    Err(error) => {
                        eprintln!("tmt: running source mutants serially: {error:#}");
                        return consume(&mut serial);
                    }
                };
                let longest = changed_sources.longest_rebuild.get();
                let jobs =
                    (std::thread::available_parallelism().map_or(1, usize::from) / workers).max(1);
                use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
                let next = AtomicUsize::new(0);
                let stopped = AtomicBool::new(false);
                let relative_root = root_file.strip_prefix(&copy)?;
                let worker =
                    |(cleanup, bins): (ScratchDir, Vec<TestBinary>),
                     send: &std::sync::mpsc::Sender<(usize, Result<Attempt>)>| {
                        let dir = &cleanup.0;
                        let root = dir.join("src");
                        let local = root.join(&relative_copy);
                        let target = dir.join("target");
                        let state = WorkCopy::open_with_copy_root(dir, &root, &local);
                        let bins: Vec<_> = bins.iter().collect();
                        let disk = OnDisk { copy: &local };
                        let changed = ChangedSources::new(&disk).within(&local);
                        changed.longest_rebuild.set(longest);
                        let lint = LintCap::for_directory(&local);
                        let root_path = local.join(relative_root);
                        let compile = |mode, limit| {
                            let start = Instant::now();
                            let out = compile_tests(
                                dir,
                                &local,
                                &target,
                                &lint,
                                mode,
                                Some(jobs),
                                false,
                                Some(limit),
                                &mut |_| {},
                            )?;
                            if out.status.success() {
                                changed.timed(
                                    &String::from_utf8_lossy(&out.stdout),
                                    &root_path,
                                    start.elapsed(),
                                );
                            }
                            Ok(out)
                        };
                        struct StopOnPanic<'a>(&'a std::sync::atomic::AtomicBool);
                        impl Drop for StopOnPanic<'_> {
                            fn drop(&mut self) {
                                if std::thread::panicking() {
                                    self.0.store(true, Ordering::Relaxed);
                                }
                            }
                        }
                        let _panic_guard = StopOnPanic(&stopped);
                        while !stopped.load(Ordering::Relaxed)
                            && !crate::interrupt::is_interrupted()
                        {
                            let position = next.fetch_add(1, Ordering::Relaxed);
                            let Some(&index) = live.get(position) else {
                                break;
                            };
                            let result =
                                evaluate(index, &state, &changed, &bins, workers, &compile);
                            if result.is_err() {
                                stopped.store(true, Ordering::Relaxed);
                            }
                            if send.send((position, result)).is_err() {
                                break;
                            }
                        }
                    };
                std::thread::scope(|scope| {
                    let worker = &worker;
                    let (tx, rx) = std::sync::mpsc::channel();
                    for prepared in prepared {
                        let tx = tx.clone();
                        scope.spawn(move || worker(prepared, &tx));
                    }
                    drop(tx);
                    // Drain in completion order. Closing every sender also releases
                    // the worker scratch directories before any serial recheck.
                    let completed = ordered_source_results(rx, live.len(), |position, attempt| {
                        if !matches!(attempt.0.0, Some(Outcome::Timeout | Outcome::ExternalKill)) {
                            record(live[position], attempt)?;
                        }
                        Ok(())
                    });
                    if completed.is_err() {
                        stopped.store(true, Ordering::Relaxed);
                    }
                    let mut remaining = completed?.into_iter();
                    consume(&mut |index| {
                        let Some(attempt) = remaining.next().context("missing source slot")? else {
                            crate::interrupt::check()?;
                            bail!("source worker stopped");
                        };
                        if attempt.0.0 == Some(Outcome::ExternalKill) {
                            if options.serial_timeout_rechecks {
                                return serial(index);
                            }
                            progress.complete(progress::Outcome::Unable);
                            return Ok(attempt);
                        }
                        if attempt.0.0 != Some(Outcome::Timeout) {
                            return Ok(attempt);
                        }
                        report.timeout_rechecks.first_pass += 1;
                        if !options.serial_timeout_rechecks {
                            report.timeout_rechecks.unconfirmed += 1;
                            progress.complete(progress::Outcome::Unable);
                            return Ok(((Some(Outcome::Unable), None), None));
                        }
                        let result = serial(index);
                        match result.as_ref().map(|attempt| attempt.0.0) {
                            Ok(Some(Outcome::Timeout)) => report.timeout_rechecks.confirmed += 1,
                            Ok(Some(Outcome::Pass | Outcome::Fail)) => {
                                report.timeout_rechecks.recovered += 1
                            }
                            Ok(Some(Outcome::Unable | Outcome::ExternalKill) | None) | Err(_) => {
                                report.timeout_rechecks.unconfirmed += 1
                            }
                        }
                        result
                    })
                })?;
            }
            Ok(())
        };
        let source_start = Instant::now();
        progress::track_workers(
            options.progress,
            "source mutants",
            to_run,
            workers,
            run_sources,
        )?;
        speed_hint(
            probe_elapsed + source_start.elapsed(),
            report.mutants_timed_out,
        );
        if !report.interrupted
            && let Some(phase) = &source_checkpoint
        {
            phase.finish_if_complete()?;
        }
        for (expr, (built_count, refused_count, first_diag)) in error_expr_stats {
            if built_count == 0 && refused_count > 0 {
                let detail = first_diag
                    .as_deref()
                    .map(|d| format!(" (e.g. {})", report::sanitize_inline(d)))
                    .unwrap_or_default();
                eprintln!(
                    "tmt: warning: --error expression `{}` failed to compile at all {refused_count} candidate site(s){detail}",
                    report::sanitize_inline(&expr)
                );
            }
        }
        for (at, survivors) in survivors {
            finding_run_survivors.push((survivors.len(), false));
            report.findings.push(Finding::Survivor {
                at,
                survivors,
                witness: None,
                change_since: None,
                advice: None,
                likely_equivalent: None,
            });
        }
    }

    // A change that nothing accounts for is one that was not evaluated (counted here too
    // when the run ends before any mutant, above).
    report.mutants_not_evaluated += unevaluated_changes.len();

    // Each change since the revision, undone: do the tests tell it from what was there?
    clock.enter(Stage::Changes);
    if !report.interrupted
        && let Some(revision) = options
            .since
            .as_deref()
            .filter(|_| !options.list && options.shard.is_none() && undoes_changes)
    {
        // The hunks taken when the run started, of the texts read then: not asked again,
        // whatever was committed or edited since.
        let hunks = &since_hunks;
        let builds_changes = options.rebuild || options.source_only;
        let not_built_changes = std::cell::Cell::new(0usize);
        if !builds_changes {
            // `--rebuild` would find nothing to build for these either.
            let of_file = |file: &SourceFile| -> usize {
                let relative = file.path.strip_prefix(&copy).unwrap_or(&file.path);
                let relative = relative.to_string_lossy().with_separators();
                let of_file: Vec<_> = (hunks.iter())
                    .filter(|hunk| hunk.file == relative)
                    .cloned()
                    .collect();
                let changes = reverts::changes(&file.original, &of_file);
                if !built_sources.contains(file) {
                    return changes.len();
                }
                let same = |a: &str, b: &str| built_sources.same_program(file, a, b);
                let (outside, others): (Vec<_>, Vec<_>) =
                    changes.iter().cloned().partition(|change| {
                        (change.undone.as_deref())
                            .is_some_and(|undone| same(&file.original, undone))
                    });
                // Several that count only together are tried together: those do need it.
                let count_together = match (
                    reverts::all_undone(&file.original, &changes),
                    reverts::all_undone(&file.original, &others),
                ) {
                    (Some(all), Some(without)) => !same(&all, &without),
                    _ => true,
                };
                if count_together { 0 } else { outside.len() }
            };
            not_built_changes.set(files.iter().chain(&only_changed).map(of_file).sum());
        }
        let changed: Vec<(&SourceFile, Vec<reverts::Change>)> = files
            .iter()
            .filter(|file| built_sources.contains(file) || !options.source_only && !options.rebuild)
            .filter_map(|file| {
                let relative = file
                    .path
                    .strip_prefix(&copy)
                    .ok()?
                    .to_string_lossy()
                    .with_separators();
                let of_file: Vec<_> = hunks
                    .iter()
                    .filter(|hunk| hunk.file == relative)
                    .cloned()
                    .collect();
                let mut changes = reverts::changes(&file.original, &of_file);
                // Code this build leaves out (a feature that is off) is the same
                // program with its change undone: nothing to try.
                if options.rebuild || options.source_only {
                    for change in &mut changes {
                        // The same program undone, in every build: a `cfg` that
                        // changed may turn code on or off.
                        change.outside = change.undone.as_deref().is_some_and(|undone| {
                            built_sources.same_program(file, &file.original, undone)
                        });
                    }
                    not_built_changes.set(
                        not_built_changes.get()
                            + changes.iter().filter(|change| change.outside).count(),
                    );
                }
                (!changes.is_empty()).then_some((file, changes))
            })
            .collect();
        let not_built_changes = not_built_changes.get();
        report.mutants_not_evaluated += not_built_changes;
        report.mutants_not_compiled += not_built_changes;
        // Those are not tried alone, and still go back with the others.
        let total: usize = changed
            .iter()
            .map(|(_, changes)| changes.iter().filter(|change| !change.outside).count())
            .sum();
        // A change of the program and its tests in lines that cannot be told apart
        // would be undone with the tests: nothing is said of it.
        let mixed: usize = files
            .iter()
            .map(|file| {
                let relative = file
                    .path
                    .strip_prefix(&copy)
                    .unwrap_or(&file.path)
                    .to_string_lossy()
                    .with_separators();
                let of_file: Vec<_> = hunks
                    .iter()
                    .filter(|hunk| hunk.file == relative)
                    .cloned()
                    .collect();
                reverts::mixed(&file.original, &of_file)
            })
            .sum();
        if mixed > 0 && (options.rebuild || options.source_only) {
            report.mutants_not_evaluated += mixed;
            session.note(&format!(
                "{mixed} changes are of the program and its tests in the same lines: they are not tried undone"
            ));
        }
        if !builds_changes {
            report.mutants_not_built += not_built_reverts.saturating_sub(not_built_changes);
        } else if total > 0
            || changed.iter().any(|(_, changes)| {
                changes.iter().filter(|change| !change.is_subhunk()).count() > 1
            })
        {
            let reverts_result = (|| -> Result<()> {
                // Also with nothing to try alone: several changes of code that is left out
                // may be a change of the build together.
                session.note(&format!(
                    "building {total} changes undone, one by one (the code as it was at {})",
                    report::short_revision(revision)
                ));
                // Through the check that the next build compiles what was written, the
                // text undone and the text put back alike.
                let write = |file: &SourceFile, text: &str, suffix: &str| -> Result<()> {
                    let suffix = if file.path == root_file {
                        suffix
                    } else {
                        bin_suffix(file)
                    };
                    changed_sources.write(
                        &state,
                        &file.path,
                        &file.compiled_by,
                        built_sources.contains(file),
                        &format!("{text}{suffix}"),
                    )
                };
                // `None`: it does not build.
                let undone = |edits: &[(&SourceFile, &str)]| -> Result<Option<Outcome>> {
                    let attempted = (|| -> Result<Option<Outcome>> {
                        let write_edits = || -> Result<()> {
                            for (file, text) in edits {
                                write(file, text, root_mutant_suffix)?;
                            }
                            Ok(())
                        };
                        let write_rendered = || -> Result<()> {
                            for (file, _) in edits {
                                let rendered =
                                    file.rendered.as_ref().expect("rendered before building");
                                write(file, &rendered.text, &root_suffix)?;
                            }
                            Ok(())
                        };
                        write_edits()?;
                        Ok(
                            match build_confirmed(&mut || write_rendered(), &mut || write_edits())?
                                .0
                            {
                                SourceBuild::Built => {
                                    // Check that reverting the change did not silently remove
                                    // any baseline test (for example, undoing `pub mod foo;`).
                                    let mut removed_tests = Vec::new();
                                    for bin in &by_speed {
                                        match &bin.runner {
                                            Runner::Exe(exe) if !bin.tests.is_empty() => {
                                                let current_all = list_tests(
                                                    exe,
                                                    &bin.cwd,
                                                    &bin.git_ceiling,
                                                    false,
                                                    false,
                                                    bin.work_lock.as_deref(),
                                                    baseline_budget,
                                                )?;
                                                let current_ignored = list_tests(
                                                    exe,
                                                    &bin.cwd,
                                                    &bin.git_ceiling,
                                                    true,
                                                    false,
                                                    bin.work_lock.as_deref(),
                                                    baseline_budget,
                                                )
                                                .unwrap_or_default();
                                                for t in &bin.tests {
                                                    if !current_all.contains(t)
                                                        || current_ignored.contains(t)
                                                    {
                                                        removed_tests.push(t.clone());
                                                    }
                                                }
                                            }
                                            Runner::Isolated {
                                                exe, test, ignored, ..
                                            } => {
                                                let current = list_tests(
                                                    exe,
                                                    &bin.cwd,
                                                    &bin.git_ceiling,
                                                    *ignored,
                                                    false,
                                                    bin.work_lock.as_deref(),
                                                    baseline_budget,
                                                )?;
                                                if !current.contains(test) {
                                                    removed_tests.push(test.clone());
                                                }
                                            }
                                            Runner::Nextest {
                                                copy,
                                                target_dir,
                                                profile,
                                                opt_level,
                                                packages,
                                                flags,
                                                lint_cap,
                                            } if !bin.tests.is_empty() => {
                                                let current = list_nextest_tests(
                                                    copy,
                                                    target_dir,
                                                    profile.as_deref(),
                                                    *opt_level,
                                                    &nextest_flags(packages, copy, flags),
                                                    lint_cap,
                                                    &bin.git_ceiling,
                                                    bin.work_lock.as_deref(),
                                                )?;
                                                for t in &bin.tests {
                                                    if !current.contains(t) {
                                                        removed_tests.push(t.clone());
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                    if !removed_tests.is_empty() {
                                        session.note(&format!(
                                        "reverting this change removed {} baseline test(s) (e.g. `{}`); marking revert as not evaluated",
                                        removed_tests.len(),
                                        report::sanitize_inline(&removed_tests[0])
                                    ));
                                        Some(Outcome::Unable)
                                    } else {
                                        Some(run_source_tests(&by_speed, 1)?)
                                    }
                                }
                                SourceBuild::Refused => None,
                                SourceBuild::Failed(why) => {
                                    failed_builds.set(failed_builds.get() + 1);
                                    session.note(&format!(
                                "a build failed without the compiler refusing the code; the change undone is not evaluated: {why}"
                            ));
                                    Some(Outcome::Unable)
                                }
                            },
                        )
                    })();
                    // The files as they were, whatever went wrong.
                    for (file, _) in edits {
                        let rendered = file.rendered.as_ref().expect("rendered before building");
                        write(file, &rendered.text, &root_suffix)?;
                    }
                    attempted
                };
                let mut judged = |outcome: Option<Outcome>, at: report::Location, what: String| {
                    match outcome {
                        None => report.unviable_mutants += 1,
                        Some(Outcome::Unable | Outcome::ExternalKill) => {
                            report.mutants_not_evaluated += 1;
                            report.external_sigkills +=
                                usize::from(outcome == Some(Outcome::ExternalKill));
                        }
                        Some(outcome) => {
                            report.mutants_run += 1;
                            report.mutants_killed += (outcome != Outcome::Pass) as usize;
                            report.mutants_timed_out += (outcome == Outcome::Timeout) as usize;
                            report.mutants_survived += (outcome == Outcome::Pass) as usize;
                        }
                    }
                    if outcome == Some(Outcome::Pass) {
                        finding_run_survivors.push((1, false));
                        report.findings.push(Finding::Survivor {
                            at,
                            survivors: vec![what],
                            witness: None,
                            advice: None,
                            change_since: Some(revision.to_string()),
                            likely_equivalent: None,
                        });
                    }
                };
                let place = |file: &SourceFile, change: &reverts::Change| report::Location {
                    file: file.display.clone(),
                    line: change.line,
                    column: 1,
                    code: change.code.clone(),
                    origin: report::Origin {
                        // Without the line end that the range of whole lines has.
                        end: report::SiteEnd::Offset(
                            file.original[..change.range.1.min(file.original.len())]
                                .trim_end()
                                .len(),
                        ),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                // A change that does not build alone may be one part of several that belong
                // together: then all of the file's are undone at once, and at last all of all.
                let mut stuck_files = 0;
                for (file, changes) in &changed {
                    let mut stuck = false;
                    let whole_total = changes.iter().filter(|change| !change.is_subhunk()).count();
                    let whole_alone = changes
                        .iter()
                        .filter(|change| !change.is_subhunk() && !change.outside)
                        .count();
                    for change in changes.iter().filter(|change| !change.outside) {
                        let outcome = match &change.undone {
                            Some(text) => undone(&[(file, text.as_str())])?,
                            None => None,
                        };
                        if !change.is_subhunk() {
                            stuck |= outcome.is_none();
                        }
                        judged(outcome, place(file, change), change.describe());
                    }
                    // All together: where one does not build alone, and where what is left
                    // out now is built once the others are undone (a `cfg` that changed
                    // along with the code under it), which shows as another program with
                    // those changes undone too than without them.
                    let whole = reverts::all_undone(&file.original, changes);
                    let same = |a: &str, b: &str| built_sources.same_program(file, a, b);
                    let tried: Vec<reverts::Change> = changes
                        .iter()
                        .filter(|change| !change.outside)
                        .cloned()
                        .collect();
                    let left_out_matter = whole_alone < whole_total
                        && match (&whole, reverts::all_undone(&file.original, &tried)) {
                            (Some(all), Some(without)) => !same(all, &without),
                            _ => true,
                        };
                    // And never a program that is the one that is there.
                    let another = whole
                        .as_deref()
                        .is_none_or(|all| !same(all, &file.original));
                    if whole_total > 1 && another && (stuck || left_out_matter) {
                        let outcome = match &whole {
                            Some(text) => undone(&[(file, text.as_str())])?,
                            None => None,
                        };
                        stuck = outcome.is_none();
                        let first_whole = changes
                            .iter()
                            .find(|change| !change.is_subhunk())
                            .unwrap_or(&changes[0]);
                        judged(
                            outcome,
                            place(file, first_whole),
                            format!("with all {whole_total} changes to this file undone"),
                        );
                    }
                    stuck_files += usize::from(stuck);
                }
                // All files together: where a file's changes do not build even together,
                // and where code that is left out changed, which may count only with the
                // changes of another file undone.
                let with_left_out = changed.iter().any(|(_, changes)| {
                    changes
                        .iter()
                        .any(|change| !change.is_subhunk() && change.outside)
                });
                if (stuck_files > 0 || with_left_out) && changed.len() > 1 {
                    let whole: Option<Vec<String>> = changed
                        .iter()
                        .map(|(file, changes)| reverts::all_undone(&file.original, changes))
                        .collect();
                    let same = |file: &SourceFile, a: &str, b: &str| {
                        built_sources.same_program(file, a, b)
                    };
                    // Never the program that is there: in some file it has to be another.
                    let another = whole.as_ref().is_none_or(|texts| {
                        changed
                            .iter()
                            .zip(texts)
                            .any(|((file, _), text)| !same(file, text, &file.original))
                    });
                    // And what is left out has to count: another program with it undone
                    // too than with the other changes alone.
                    let left_out_matter = whole.as_ref().is_none_or(|texts| {
                        changed.iter().zip(texts).any(|((file, changes), text)| {
                            let tried: Vec<reverts::Change> = changes
                                .iter()
                                .filter(|change| !change.outside)
                                .cloned()
                                .collect();
                            reverts::all_undone(&file.original, &tried)
                                .is_none_or(|without| !same(file, text, &without))
                        })
                    });
                    if another && (stuck_files > 0 || (with_left_out && left_out_matter)) {
                        let outcome = match &whole {
                            Some(texts) => {
                                let edits: Vec<(&SourceFile, &str)> = changed
                                    .iter()
                                    .zip(texts)
                                    .map(|((file, _), text)| (*file, text.as_str()))
                                    .collect();
                                undone(&edits)?
                            }
                            None => None,
                        };
                        let (file, changes) = &changed[0];
                        judged(
                            outcome,
                            place(file, &changes[0]),
                            format!("with every change undone, in all {} files", changed.len()),
                        );
                    }
                }
                Ok(())
            })();
            match reverts_result {
                Ok(()) => {}
                Err(err)
                    if crate::interrupt::is_interrupted()
                        || crate::interrupt::is_interrupted_err(&err) =>
                {
                    report.interrupted = true;
                }
                Err(err) => return Err(err),
            }
        }
    }

    // File by file: the test that shows a difference is put at the end of the file the
    // candidate is of, where the names of the file are in scope.
    let mut witness_files: Vec<&PathBuf> = vec![];
    for candidate in &witness_candidates {
        if !witness_files.contains(&&candidate.file) {
            witness_files.push(&candidate.file);
        }
    }
    clock.enter(Stage::Witnesses);
    let witness_result = (|| -> Result<()> {
        for (file_idx, witness_file) in witness_files.iter().enumerate() {
            if report.interrupted || crate::interrupt::is_interrupted() {
                report.interrupted = true;
                for remaining_file in &witness_files[file_idx..] {
                    report.mutants_not_evaluated += witness_candidates
                        .iter()
                        .filter(|candidate| {
                            candidate.file == **remaining_file && !candidate.existing
                        })
                        .count();
                }
                break;
            }
            let in_root = **witness_file == root_file;
            let file = files
                .iter()
                .find(|file| file.path == **witness_file)
                .expect("witness candidates are of files that are analysed");
            let rendered = file.rendered.as_ref().expect("rendered before building");
            let left_out_here = built_sources.left_out(file);
            let restore = format!("{}{}", rendered.text, suffix_for(file));
            let library_runners: Vec<_> = session
                .binaries
                .iter()
                .filter(|bin| {
                    root_exe
                        .as_deref()
                        .is_some_and(|exe| bin.runner.executable() == Some(exe))
                })
                .collect();
            let ignored = match library_runners
                .iter()
                .find_map(|bin| match &bin.runner {
                    Runner::Exe(exe) => Some(list_tests(
                        exe,
                        &bin.cwd,
                        &bin.git_ceiling,
                        true,
                        false,
                        bin.work_lock.as_deref(),
                        baseline_budget,
                    )),
                    _ => None,
                })
                .transpose()
            {
                Ok(ignored) => ignored.unwrap_or_default(),
                Err(err)
                    if crate::interrupt::is_interrupted()
                        || crate::interrupt::is_interrupted_err(&err) =>
                {
                    report.interrupted = true;
                    for remaining_file in &witness_files[file_idx..] {
                        report.mutants_not_evaluated += witness_candidates
                            .iter()
                            .filter(|candidate| {
                                candidate.file == **remaining_file && !candidate.existing
                            })
                            .count();
                    }
                    break;
                }
                Err(err) => return Err(err),
            };
            let witness_candidates: Vec<&witness::Candidate> = witness_candidates
                .iter()
                .filter(|candidate| candidate.file == **witness_file)
                .collect();
            let runner_for = |scenario: &witness::Scenario| {
                library_runners.iter().copied().find(|bin| {
                    scenario
                        .source_test
                        .as_ref()
                        .is_none_or(|required| match &bin.runner {
                            // In a file that is a module, the test's name comes after the
                            // module's.
                            Runner::Exe(_) if !in_root => {
                                let inner = format!("::{required}");
                                bin.tests
                                    .iter()
                                    .any(|test| test.ends_with(&inner) && !ignored.contains(test))
                            }
                            Runner::Exe(_) => {
                                bin.tests.contains(required) && !ignored.contains(required)
                            }
                            Runner::Isolated { test, .. } if !in_root => {
                                test.ends_with(&format!("::{required}"))
                            }
                            Runner::Isolated { test, .. } => test == required,
                            Runner::Doc { .. } | Runner::Nextest { .. } | Runner::Custom { .. } => {
                                false
                            }
                        })
                })
            };
            let write_edits = |edits: &[witness::Edit]| -> Result<bool> {
                let Some(source) = witness::render_edits(&file.original, edits, None) else {
                    return Ok(false);
                };
                let suffix = if in_root {
                    root_mutant_suffix
                } else {
                    bin_suffix(file)
                };
                changed_sources.write(
                    &state,
                    &file.path,
                    &file.compiled_by,
                    built_sources.contains(file),
                    &format!("{source}{suffix}"),
                )?;
                Ok(true)
            };
            // The file as it was: the next build has to compile that too.
            let write_restored = |restore: &str| -> Result<()> {
                changed_sources.write(
                    &state,
                    &file.path,
                    &file.compiled_by,
                    built_sources.contains(file),
                    restore,
                )
            };
            let suite = |edits: &[witness::Edit]| -> Result<Option<Outcome>> {
                if !write_edits(edits)? {
                    return Ok(None);
                }
                let (built, _) = build_confirmed(&mut || write_restored(&restore), &mut || {
                    write_edits(edits).map(drop)
                })?;
                Ok(match built {
                    SourceBuild::Built => Some(run_source_tests(&by_speed, 1)?),
                    SourceBuild::Refused => None,
                    SourceBuild::Failed(why) => {
                        failed_builds.set(failed_builds.get() + 1);
                        session.note(&format!(
                        "a build failed without the compiler refusing the code; the mutant is not evaluated: {why}"
                    ));
                        Some(Outcome::Unable)
                    }
                })
            };
            let compile_observer = |edits: &[witness::Edit]| -> Result<Option<PathBuf>> {
                if !write_edits(edits)? {
                    return Ok(None);
                }
                // An observer that cargo did not rebuild observes the previous source.
                let build = match build_changed(true)? {
                    (SourceBuild::Built, Some(build)) => build,
                    // The generated test was not built although nothing refused it: a
                    // failed build, as that of the suite would be.
                    (SourceBuild::Failed(why), _) => {
                        failed_builds.set(failed_builds.get() + 1);
                        session.note(&format!(
                            "the build of a distinguishing test failed without the compiler refusing the code: {why}"
                        ));
                        return Ok(None);
                    }
                    _ => return Ok(None),
                };
                let artifacts = parse_build_output(
                    &String::from_utf8_lossy(&build.stdout),
                    &[package.name.as_str()],
                );
                Ok(root_test_exe(&artifacts))
            };
            let observe = |scenario: &witness::Scenario,
                           baseline: &TestBinary,
                           edits: &[witness::Edit],
                           field_path: Option<&str>,
                           expected: Option<&str>|
             -> Result<Option<witness::Observation>> {
                let test = scenario.test_edit_with_field(
                    &file.original,
                    witness::TEST_NAME,
                    field_path,
                    expected,
                );
                let edits: Vec<_> = edits.iter().cloned().chain([test]).collect();
                let Some(exe) = compile_observer(&edits)? else {
                    return Ok(None);
                };
                observe_witness(
                    baseline,
                    exe,
                    wrapper.as_deref(),
                    scenario,
                    witness::TEST_NAME,
                    expected.is_some(),
                    in_root,
                    baseline_budget,
                )
            };
            let witness_checkpoint = if checkpoint.is_some() {
                let keys = witness_candidates
                    .iter()
                    .map(|candidate| {
                        let edits = candidate
                            .edits
                            .iter()
                            .map(|edit| (&edit.span, &edit.replacement))
                            .collect::<Vec<_>>();
                        serde_json::to_string(&(&candidate.description, edits))
                    })
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let name = if in_root {
                    "witness".to_string()
                } else {
                    format!("witness:{}", file.display)
                };
                phase(&name, keys)?
            } else {
                None
            };
            let mut survivors = vec![];
            let mut claimed = BTreeSet::new();
            let mut witness_loop_interrupted = false;
            // Code this build leaves out has no mutant to run.
            let not_compiled: Vec<bool> = witness_candidates
                .iter()
                .map(|candidate| {
                    !built_sources.contains(file)
                        || candidate.edits.iter().any(|edit| {
                            left_out_here
                                .iter()
                                .any(|(from, to)| *from <= edit.span.start && edit.span.end <= *to)
                        })
                })
                .collect();
            let to_run = not_compiled.iter().filter(|left_out| !**left_out).count();
            if options.progress {
                let mut remaining = 0usize;
                for (index, left_out) in not_compiled.iter().enumerate() {
                    if *left_out {
                        continue;
                    }
                    let cached = witness_checkpoint
                        .as_ref()
                        .map(|phase| phase.get::<WitnessTrial>(index))
                        .transpose()?
                        .flatten();
                    if cached.is_none() {
                        remaining += 1;
                    }
                }
                let label = format!("source witness mutant(s) in {}", file.display);
                if let Some(msg) = progress::format_initial_estimate(
                    true,
                    &label,
                    remaining,
                    1,
                    baseline_build,
                    baseline_test,
                    source_work(remaining),
                ) {
                    session.note(&msg);
                }
            }
            progress::track(
                options.progress,
                "source witness mutants",
                to_run,
                |progress| -> Result<()> {
                    for (index, candidate) in witness_candidates.iter().copied().enumerate() {
                        if crate::interrupt::is_interrupted() {
                            report.mutants_not_evaluated += witness_candidates[index..]
                                .iter()
                                .filter(|c| !c.existing)
                                .count();
                            report.interrupted = true;
                            witness_loop_interrupted = true;
                            break;
                        }
                        let cached = witness_checkpoint
                            .as_ref()
                            .map(|phase| phase.get::<WitnessTrial>(index))
                            .transpose()?
                            .flatten();
                        let was_cached = cached.is_some();
                        let at = witness_location(file, candidate);
                        if not_compiled[index] {
                            if let Some(phase) =
                                witness_checkpoint.as_ref().filter(|_| cached.is_none())
                            {
                                phase.record(index, &WitnessTrial::Inapplicable)?;
                            }
                            if !candidate.existing {
                                report.mutants_not_evaluated += 1;
                                report.mutants_not_compiled += 1;
                                let span = &candidate.edits[0].span;
                                report.skipped.push(report::SkippedSite::new(
                                    at,
                                    file.lines.position(&file.original, span.end),
                                    report::SkipReason::SourceNotBuilt,
                                    Some("under a `cfg` that is off in this build".to_string()),
                                ));
                            }
                            continue;
                        }
                        let existing = candidate
                            .existing
                            .then(|| {
                                report.findings.iter().position(|finding| {
                                    let location = finding.at();
                                    location.file == at.file
                                        && location.line == at.line
                                        && location.column == at.column
                                        && finding.has_survivor(&candidate.description)
                                        && candidate.finding_at.as_ref().is_none_or(|found| {
                                            // A body has one finding for all its values.
                                            location.origin.site.is_empty()
                                                || location.origin.site == found.site
                                        })
                                        && (candidate.finding_at.is_none()
                                            || !matches!(finding, Finding::InputGap { .. }))
                                })
                            })
                            .flatten();
                        // One stronger assertion is enough for a finding, but wait until a
                        // witness actually verifies before claiming it so later surviving
                        // mutants on the same finding still get a turn if an earlier one fails.
                        let existing = existing.filter(|index| {
                            candidate.finding_at.is_none() || !claimed.contains(index)
                        });
                        let scenarios: Vec<_> = candidate
                            .scenarios
                            .iter()
                            .filter_map(|scenario| {
                                runner_for(scenario).map(|runner| (scenario, runner))
                            })
                            .take(4)
                            .collect();
                        let paired = candidate.edits.len() > 1;
                        if (candidate.existing && (existing.is_none() || scenarios.is_empty()))
                            || (paired && scenarios.is_empty())
                        {
                            if let Some(phase) =
                                witness_checkpoint.as_ref().filter(|_| cached.is_none())
                            {
                                phase.record(index, &WitnessTrial::Inapplicable)?;
                            }
                            if was_cached {
                                progress.complete_cached(progress::Outcome::Unviable);
                            } else {
                                progress.complete(progress::Outcome::Unviable);
                            }
                            continue;
                        }
                        // A compound survivor is interesting only if each component fails on
                        // its own. Test the source edits without any generated witness tests.
                        let trial = if let Some(cached) = cached {
                            cached
                        } else {
                            let attempted = (|| -> Result<WitnessTrial> {
                                if paired {
                                    for edit in &candidate.edits {
                                        match compound_component(suite(std::slice::from_ref(edit))?)
                                        {
                                            Component::FoundOut => {}
                                            Component::Unable(reason) => {
                                                return Ok(WitnessTrial::Evaluated(reason));
                                            }
                                            Component::SurvivesAlone => {
                                                return Ok(WitnessTrial::Inapplicable);
                                            }
                                        }
                                    }
                                }
                                Ok(suite(&candidate.edits)?
                                    .map_or(WitnessTrial::Unviable, WitnessTrial::Evaluated))
                            })();
                            write_restored(&restore)?;
                            let trial = match attempted {
                                Ok(trial) => trial,
                                Err(err)
                                    if crate::interrupt::is_interrupted()
                                        || crate::interrupt::is_interrupted_err(&err) =>
                                {
                                    report.mutants_not_evaluated += witness_candidates[index..]
                                        .iter()
                                        .filter(|c| !c.existing)
                                        .count();
                                    report.interrupted = true;
                                    witness_loop_interrupted = true;
                                    break;
                                }
                                Err(err) => return Err(err),
                            };
                            if let Some(phase) = &witness_checkpoint
                                && !matches!(
                                    trial,
                                    WitnessTrial::Evaluated(
                                        Outcome::Unable | Outcome::ExternalKill
                                    )
                                )
                            {
                                phase.record(index, &trial)?;
                            }
                            trial
                        };
                        let outcome = match trial {
                            WitnessTrial::Inapplicable => {
                                if was_cached {
                                    progress.complete_cached(progress::Outcome::Unviable);
                                } else {
                                    progress.complete(progress::Outcome::Unviable);
                                }
                                continue;
                            }
                            WitnessTrial::Unviable => {
                                if was_cached {
                                    progress.complete_cached(progress::Outcome::Unviable);
                                } else {
                                    progress.complete(progress::Outcome::Unviable);
                                }
                                report.unviable_mutants += usize::from(!candidate.existing);
                                continue;
                            }
                            WitnessTrial::Evaluated(outcome) => outcome,
                        };
                        if was_cached {
                            progress.complete_cached(outcome.into());
                        } else {
                            progress.complete(outcome.into());
                        }
                        // A stopped witness leaves the run incomplete even when the
                        // original survivor already contributed to the mutant totals.
                        report.external_sigkills += usize::from(outcome == Outcome::ExternalKill);
                        if !candidate.existing {
                            match outcome {
                                Outcome::Unable | Outcome::ExternalKill => {
                                    report.mutants_not_evaluated += 1;
                                }
                                Outcome::Pass => {
                                    if was_cached && let Some(phase) = witness_checkpoint.as_ref() {
                                        phase.mark_reused();
                                    }
                                    witness_evaluated_lines.insert((file.display.clone(), at.line));
                                    report.mutants_run += 1;
                                    report.mutants_survived += 1;
                                }
                                Outcome::Fail => {
                                    if was_cached && let Some(phase) = witness_checkpoint.as_ref() {
                                        phase.mark_reused();
                                    }
                                    witness_evaluated_lines.insert((file.display.clone(), at.line));
                                    *killed_by_loc
                                        .entry((
                                            file.display.clone(),
                                            at.line,
                                            at.column,
                                            "survivor",
                                        ))
                                        .or_insert(0) += 1;
                                    report.mutants_run += 1;
                                    report.mutants_killed += 1;
                                }
                                Outcome::Timeout => {
                                    if was_cached && let Some(phase) = witness_checkpoint.as_ref() {
                                        phase.mark_reused();
                                    }
                                    witness_evaluated_lines.insert((file.display.clone(), at.line));
                                    *killed_by_loc
                                        .entry((
                                            file.display.clone(),
                                            at.line,
                                            at.column,
                                            "survivor",
                                        ))
                                        .or_insert(0) += 1;
                                    report.mutants_run += 1;
                                    report.mutants_killed += 1;
                                    report.mutants_timed_out += 1;
                                }
                            }
                        }
                        if outcome == Outcome::Pass {
                            survivors.push(WitnessSurvivor {
                                candidate,
                                at,
                                existing,
                                scenarios,
                            });
                        }
                    }
                    Ok(())
                },
            )?;

            if !witness_loop_interrupted
                && !crate::interrupt::is_interrupted()
                && let Some(phase) = &witness_checkpoint
            {
                phase.finish_if_complete()?;
            }
            let record_unwitnessed_survivors =
                |survivors: Vec<WitnessSurvivor<'_>>,
                 report: &mut Report,
                 finding_run_survivors: &mut Vec<(usize, bool)>| {
                    for survivor in survivors {
                        if survivor.existing.is_none() {
                            finding_run_survivors.push((1, false));
                            report.findings.push(Finding::Survivor {
                                at: survivor.at,
                                survivors: vec![survivor.candidate.description.clone()],
                                advice: survivor.candidate.advice.clone(),
                                witness: None,
                                change_since: None,
                                likely_equivalent: None,
                            });
                        }
                    }
                };
            if witness_loop_interrupted || crate::interrupt::is_interrupted() {
                report.interrupted = true;
                record_unwitnessed_survivors(survivors, &mut report, &mut finding_run_survivors);
                continue;
            }
            let originals = shared_witnesses(
                &file.original,
                &survivors,
                wrapper.as_deref(),
                in_root,
                baseline_budget,
                compile_observer,
                note,
            );
            if !survivors.is_empty() {
                write_restored(&restore)?;
            }
            let originals = match originals {
                Ok(originals) => originals,
                Err(err)
                    if crate::interrupt::is_interrupted()
                        || crate::interrupt::is_interrupted_err(&err) =>
                {
                    report.interrupted = true;
                    record_unwitnessed_survivors(
                        survivors,
                        &mut report,
                        &mut finding_run_survivors,
                    );
                    continue;
                }
                Err(err) => return Err(err),
            };

            progress::track(
                options.progress,
                "distinguishing tests",
                survivors.len(),
                |progress| -> Result<()> {
                    for (survivor, original) in survivors.into_iter().zip(originals) {
                        if report.interrupted || crate::interrupt::is_interrupted() {
                            report.interrupted = true;
                            if survivor.existing.is_none() {
                                finding_run_survivors.push((1, false));
                                report.findings.push(Finding::Survivor {
                                    at: survivor.at,
                                    survivors: vec![survivor.candidate.description.clone()],
                                    advice: survivor.candidate.advice.clone(),
                                    witness: None,
                                    change_since: None,
                                    likely_equivalent: None,
                                });
                            }
                            continue;
                        }
                        if survivor.existing.is_some_and(|index| {
                            survivor.candidate.finding_at.is_some() && claimed.contains(&index)
                        }) {
                            progress.complete(progress::Outcome::Unable);
                            continue;
                        }
                        let mut evidence = None;
                        let mut original = original;
                        for (scenario, baseline) in survivor.scenarios {
                            if report.interrupted || crate::interrupt::is_interrupted() {
                                report.interrupted = true;
                                break;
                            }
                            let shared = original.take();
                            let distinction = (|| -> Result<_> {
                                if let Some(shared) = shared {
                                    // Keep the harness and test name identical on both sides.
                                    let edits: Vec<_> = survivor
                                        .candidate
                                        .edits
                                        .iter()
                                        .chain(shared.tests.iter())
                                        .cloned()
                                        .collect();
                                    if let Some(exe) = compile_observer(&edits)? {
                                        let mutant = match observe_witness(
                                            baseline,
                                            exe,
                                            wrapper.as_deref(),
                                            scenario,
                                            &shared.name,
                                            true,
                                            in_root,
                                            baseline_budget,
                                        ) {
                                            Ok(obs) => obs,
                                            Err(err)
                                                if crate::interrupt::is_interrupted()
                                                    || crate::interrupt::is_interrupted_err(
                                                        &err,
                                                    ) =>
                                            {
                                                return Err(err);
                                            }
                                            Err(_) => None,
                                        };
                                        if let Some(mutant) = mutant
                                            && mutant.equals_expected == Some(false)
                                        {
                                            // Re-check the preserved original binary after the mutant
                                            // run to reject monotonic external-state drift without rebuilding.
                                            let rechecked = match observe_witness(
                                                baseline,
                                                shared.original_exe.path.clone(),
                                                wrapper.as_deref(),
                                                scenario,
                                                &shared.name,
                                                true,
                                                in_root,
                                                baseline_budget,
                                            ) {
                                                Ok(obs) => obs,
                                                Err(err)
                                                    if crate::interrupt::is_interrupted()
                                                        || crate::interrupt::is_interrupted_err(
                                                            &err,
                                                        ) =>
                                                {
                                                    return Err(err);
                                                }
                                                Err(_) => None,
                                            };
                                            if rechecked.is_some_and(|rechecked| {
                                                rechecked.equals_expected == Some(true)
                                                    && rechecked.value == shared.value
                                            }) && let Some(verified) =
                                                scenario.verified(shared.value, mutant.value)
                                            {
                                                return Ok(Some(verified));
                                            }
                                        }
                                    }
                                    // A combined build can fail or the code can depend on
                                    // the harness. Retry the original input in isolation.
                                }
                                let Some(original) = observe(scenario, baseline, &[], None, None)?
                                else {
                                    return Ok(None);
                                };
                                let value = original.value;
                                if witness::is_expected_literal(&value) {
                                    let Some(mutant) = observe(
                                        scenario,
                                        baseline,
                                        &survivor.candidate.edits,
                                        None,
                                        Some(&value),
                                    )?
                                    else {
                                        return Ok(None);
                                    };
                                    if mutant.equals_expected != Some(false)
                                        || value == mutant.value
                                    {
                                        return Ok(None);
                                    }
                                    let Some(checked) =
                                        observe(scenario, baseline, &[], None, Some(&value))?
                                    else {
                                        return Ok(None);
                                    };
                                    if checked.equals_expected != Some(true)
                                        || checked.value != value
                                    {
                                        return Ok(None);
                                    }
                                    return Ok(scenario.verified(value, mutant.value));
                                }
                                // Multi-field Debug struct: narrow to a single differing public
                                // literal field and compiler-verify `&result.<path> == &(<val>)`.
                                if witness::parse_debug_struct(&value).is_none() {
                                    return Ok(None);
                                }
                                let Some(raw_mutant) = observe(
                                    scenario,
                                    baseline,
                                    &survivor.candidate.edits,
                                    None,
                                    None,
                                )?
                                else {
                                    return Ok(None);
                                };
                                let Some((path, field_orig, _)) =
                                    witness::narrow_struct_field(&value, &raw_mutant.value)
                                else {
                                    return Ok(None);
                                };
                                if !witness::is_expected_literal(&field_orig) {
                                    return Ok(None);
                                }
                                let field_path = path.join(".");
                                let Some(mutant) = observe(
                                    scenario,
                                    baseline,
                                    &survivor.candidate.edits,
                                    Some(&field_path),
                                    Some(&field_orig),
                                )?
                                else {
                                    return Ok(None);
                                };
                                if mutant.equals_expected != Some(false)
                                    || mutant.value != raw_mutant.value
                                    || value == mutant.value
                                {
                                    return Ok(None);
                                }
                                let Some(checked) = observe(
                                    scenario,
                                    baseline,
                                    &[],
                                    Some(&field_path),
                                    Some(&field_orig),
                                )?
                                else {
                                    return Ok(None);
                                };
                                if checked.equals_expected != Some(true) || checked.value != value {
                                    return Ok(None);
                                }
                                Ok(scenario.verified_field(
                                    value,
                                    mutant.value,
                                    field_path,
                                    field_orig,
                                ))
                            })();
                            match distinction {
                                Ok(Some(mut verified)) => {
                                    let edits = survivor.candidate.edits.len();
                                    verified.individually_killed = (edits > 1).then_some(edits);
                                    evidence = Some(verified);
                                    break;
                                }
                                Ok(None) => {}
                                Err(err)
                                    if crate::interrupt::is_interrupted()
                                        || crate::interrupt::is_interrupted_err(&err) =>
                                {
                                    report.interrupted = true;
                                    break;
                                }
                                Err(err) => note(&format!(
                                    "could not check a distinguishing test for {}: {err:#}",
                                    scenario.expression,
                                )),
                            }
                        }
                        write_restored(&restore)?;
                        progress.complete(Outcome::Pass.into());
                        if let Some(index) = survivor.existing {
                            if let Some(evidence) = evidence {
                                report.findings[index].set_witness(evidence);
                                if survivor.candidate.finding_at.is_some() {
                                    claimed.insert(index);
                                }
                            }
                        } else {
                            finding_run_survivors.push((1, false));
                            report.findings.push(Finding::Survivor {
                                at: survivor.at,
                                survivors: vec![survivor.candidate.description.clone()],
                                advice: survivor
                                    .candidate
                                    .advice
                                    .clone()
                                    .filter(|_| evidence.is_none()),
                                witness: evidence,
                                change_since: None,
                                likely_equivalent: None,
                            });
                        }
                    }
                    Ok(())
                },
            )?;
        }
        Ok(())
    })();
    match witness_result {
        Ok(()) => {}
        Err(err)
            if crate::interrupt::is_interrupted() || crate::interrupt::is_interrupted_err(&err) =>
        {
            report.interrupted = true;
        }
        Err(err) => return Err(err),
    }

    if tests_not_put_back.get() && !crate::interrupt::is_interrupted() {
        report.interrupted = false;
    }
    if crate::interrupt::is_interrupted() {
        report.interrupted = true;
    }
    clock.enter(Stage::Report);
    report.failed_builds += failed_builds.get();
    report.record_evaluation();
    debug_assert_eq!(report.findings.len(), finding_run_survivors.len());
    let mut paired_findings: Vec<(Finding, (usize, bool))> = report
        .findings
        .into_iter()
        .zip(finding_run_survivors)
        .collect();
    paired_findings.sort_by(|(a, _), (b, _)| {
        let (a, b) = (a.at(), b.at());
        (&a.file, a.line, a.column).cmp(&(&b.file, b.line, b.column))
    });
    let (sorted_findings, finding_run_survivors): (Vec<_>, Vec<_>) =
        paired_findings.into_iter().unzip();
    report.findings = sorted_findings;
    let places: Vec<FilePlaces> = files
        .iter()
        .map(|file| FilePlaces {
            display: &file.display,
            source: &file.original,
            lines: &file.lines,
            places: &file.places,
        })
        .collect();
    name_findings(&mut report.findings, &places);
    let audited = report.audit.iter_mut().flat_map(|audit| {
        let built = audit.source_disagreements.iter_mut().map(|d| &mut d.at);
        audit.disagreements.iter_mut().chain(built)
    });
    for at in report.unstable.iter_mut().chain(audited) {
        if let Some(file) = places.iter().find(|file| file.display == at.file) {
            file.mark_end(at);
        }
    }
    report.weakened = report
        .findings
        .iter()
        .zip(&finding_run_survivors)
        .filter(|&(_, &(_, is_w))| is_w)
        .map(|(f, _)| f.at().clone())
        .collect();

    // 8. Findings the user has already dealt with.
    // Match `Report::record_evaluation`: any partial/incomplete evaluation must preserve
    // existing baseline entries rather than treating unbuilt/skipped/unevaluated sites as resolved.
    let preserve_all_existing = options.shard.is_some()
        || options.test_selection.is_narrowing()
        || options.rules.is_active()
        || report.is_incomplete_evaluation();
    let partial_scope =
        (is_partial_scope || preserve_all_existing).then(|| crate::baseline::PartialScope {
            scope: scope.as_ref(),
            exclude_files: &options.exclude_files,
            exclude_base_dir: Some(&session.package_dir),
            exclude_allowed_root: Some(&copy),
            preserve_all_existing,
        });
    let write_ctx = BaselineWriteContext {
        ws_package_prefix: &ws_package_prefix,
        partial_scope: partial_scope.as_ref(),
        single_package_run: batch.is_none(),
        sole_member: metadata.packages.len() == 1,
        note: &note,
    };
    apply_suppressions_and_finish(
        options,
        &files,
        &mut report,
        &finding_run_survivors,
        &killed_by_loc,
        &witness_evaluated_lines,
        // A run that gave up when the tests could not be put back has phases it never
        // began: the campaign is not complete, whatever the phases begun say.
        checkpoint.as_ref().filter(|_| !tests_not_put_back.get()),
        &write_ctx,
    )?;
    report.checkpoint_reused = checkpoint.as_ref().map_or(0, Checkpoint::applied);
    report.wrapper_grace_outcomes = wrapper_grace_counter.as_ref().map(|c| c.snapshot());
    report.timings = Some(clock.timings());
    debug_assert!(
        report.counts_reconcile(),
        "report counts do not reconcile: {report:#?}"
    );
    Ok(report)
}

fn validate_package_options(options: &Options) -> Result<Vec<&str>> {
    if let Some(shard) = options.shard
        && (!options.source_only || shard.index >= shard.count)
    {
        bail!("shards require --source-only and a valid shard index");
    }
    let mut seen_errors = HashSet::new();
    let mut error_values = vec![];
    for expression in &options.error_values {
        let expression = expression.trim();
        // The text is written into the code of probes, each on the line of its site: it
        // is one line, and has nothing in it that is not to be seen.
        if expression.chars().any(char::is_control) {
            bail!(
                "invalid --error expression {expression:?}: it has to be on one line, \
                 without control characters"
            );
        }
        let parsed = syn::parse_str::<syn::Expr>(expression)
            .with_context(|| format!("invalid --error expression {expression:?}"))?;
        if seen_errors.insert(quote::ToTokens::to_token_stream(&parsed).to_string()) {
            error_values.push(expression);
        }
    }
    let selection = &options.test_selection;
    if options.nextest.is_some() {
        if !cfg!(unix) {
            bail!("the nextest runner is available on Unix");
        }
        if !options.source_only {
            bail!("--test-tool nextest requires --source-only");
        }
        if options.doc {
            bail!("--test-tool nextest cannot be combined with --doc");
        }
        if selection.enabled() {
            let mut conflicts = Vec::new();
            if selection.wrapper.is_some() {
                conflicts.push("--test-wrapper");
            }
            if selection.has_target_filters() {
                conflicts.push("--lib/--bins/--test/--test-target");
            }
            if !selection.include.is_empty()
                || !selection.filter.is_empty()
                || !selection.exclude.is_empty()
                || selection.include_ignored
                || selection.isolate
            {
                conflicts.push("libtest test selection/isolation flags");
            }
            bail!(
                "--test-tool nextest cannot be combined with {} (select tests through the nextest profile)",
                conflicts.join(", ")
            );
        }
    }
    if options.doc && selection.enabled() {
        bail!("--doc cannot be combined with isolated test selection");
    }
    Ok(error_values)
}

/// A file that need not exist yet, with its directory as the file system names it.
fn canonical_destination(path: &Path) -> PathBuf {
    // One that is there goes by the name it has, whatever case it was given in. (It is no
    // link: `check_named` has seen to that.)
    if let Ok(found) = path.canonicalize() {
        return found;
    }
    match (path.parent().map(Path::canonicalize), path.file_name()) {
        (Some(Ok(dir)), Some(name)) => dir.join(name),
        _ => path.to_path_buf(),
    }
}

struct PreparedWorkCopy {
    workspace: PathBuf,
    work: PathBuf,
    work_lock: Option<Arc<WorkLock>>,
    copy: PathBuf,
    state: WorkCopy,
    external_deps: BTreeSet<PathBuf>,
}

pub(super) fn is_js_package_node_modules(path: &Path, root: &Path) -> bool {
    path.file_name().is_some_and(|n| n == "node_modules")
        && path
            .parent()
            .is_some_and(|parent| parent == root || parent.join("package.json").is_file())
        && fs::metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn prepare_work_copy(
    options: &Options,
    metadata: &Metadata,
    batch: Option<&WorkspaceBatch<'_>>,
    catalogue: Option<&CatalogueSnapshot>,
    note: &impl Fn(&str),
) -> Result<PreparedWorkCopy> {
    let workspace = metadata.workspace_root.canonicalize()?;
    let work = match (catalogue, &options.work_dir) {
        (None, None) => package_work_dir(options, metadata),
        (Some(CatalogueSnapshot { path: dir, .. }), _) | (None, Some(dir)) => {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            dir.canonicalize()?
        }
    };
    // The copy is brought up to date on every run, and files that are no longer wanted
    // are deleted from it. Make sure it is ours to delete from.
    if workspace.starts_with(&work) {
        bail!(
            "the work directory {} contains the workspace; choose a directory of its own",
            work.display()
        );
    }
    fs::create_dir_all(&work).with_context(|| format!("creating {}", work.display()))?;
    let work = work.canonicalize()?;
    // The user's checkpoint changes with every run: it is no part of what is tested.
    let checkpoint_file = options
        .checkpoint_file
        .as_deref()
        .map(canonical_destination);
    if let Some(path) = &checkpoint_file
        && (path.starts_with(&work) || batch.is_some_and(|batch| path.starts_with(batch.work)))
        && *path != work.join(CHECKPOINT_FILE)
    {
        bail!(
            "--checkpoint {} is inside the work directory, whose files are the tool's own; keep it elsewhere, or leave out the file to use the one there",
            report::sanitize_inline(&path.display().to_string())
        );
    }
    let work_lock = if catalogue.is_none() {
        Some(Arc::new(WorkLock::take(&work)?))
    } else {
        None
    };
    let stage_root = work.join("src");
    let copy_subdir = staged_copy_subdir(&workspace, &options.stage_external)?;
    let copy = if copy_subdir.as_os_str().is_empty() {
        stage_root.clone()
    } else {
        stage_root.join(&copy_subdir)
    };
    let marker = work.join(WORK_MARKER);
    if stage_root.exists() && !marker.exists() {
        bail!(
            "{} exists and was not created by tmt; refusing to delete it. \
                 Choose another --work-dir or remove it yourself.",
            stage_root.display()
        );
    }
    fs::write(
        &marker,
        "Working directory of tmt (targeted-mutation). Safe to delete.\n",
    )?;
    let target_dir = metadata.target_directory.clone();
    let forbidden = |path: &Path| {
        path == target_dir
            || checkpoint_file
                .as_deref()
                .is_some_and(|file| crate::checkpoint::is_file_of(file, path))
            || path == work
            || batch.is_some_and(|batch| path == batch.work)
            || path.file_name().is_some_and(|n| n == ".git")
            || (path.parent() == Some(workspace.as_path())
                && path.file_name().is_some_and(|n| n == "target"))
    };
    let state = WorkCopy::open_with_copy_root(&work, &stage_root, &copy);
    let fixtures = options
        .copy_fixtures
        .iter()
        .map(|path| fixture_relative(path))
        .collect::<Result<Vec<_>>>()?;
    let excluded = fixture_exclusions(&workspace, &fixtures, &options.copy_fixture_excludes)?;
    let fixture_forbidden = |path: &Path| forbidden(path) || excluded.contains(path);
    let skip =
        |path: &Path| fixture_forbidden(path) || is_js_package_node_modules(path, &workspace);
    if options.progress && !options.list {
        for path in &excluded {
            note(&format!(
                "excluded fixture {}",
                path.strip_prefix(&workspace).unwrap_or(path).display()
            ));
        }
    }
    if catalogue.is_none_or(|catalogue| !catalogue.ready.get()) {
        work_directory(&work, "src")?;
        real_dir(&copy, &state)?;
        if copy != stage_root {
            for ancestor in copy.ancestors() {
                if ancestor == stage_root || !ancestor.starts_with(&stage_root) {
                    break;
                }
                state.kept.borrow_mut().insert(ancestor.to_path_buf());
            }
        }
        let visible = if options.all_files {
            None
        } else {
            git_visible_files(&workspace)?
        };
        match visible {
            // Only what git would not ignore: build output, caches, local notes and secrets
            // that are kept out of the repository stay out of the copy too.
            Some(files) => {
                // Git visibility already respects `.gitignore` (including ignored `node_modules/`),
                // so tracked sources under `node_modules/` or `web/node_modules/` are preserved.
                let copied = copy_git_visible(
                    &workspace,
                    &copy,
                    files,
                    &workspace,
                    &fixture_forbidden,
                    &skip,
                    &state,
                )?;
                note(&format!(
                    "copied {copied} files (ignored files are left out)"
                ));
            }
            None => copy_tree(&workspace, &copy, &workspace, &skip, &state)?,
        }
        for relative in &fixtures {
            copy_fixture_entry(
                &workspace.join(relative),
                &copy.join(relative),
                &workspace,
                &fixture_forbidden,
                &state,
                &mut BTreeSet::new(),
            )?;
        }
        let mut staged_destinations: Vec<PathBuf> = Vec::new();
        let mut folded_ancestors: BTreeMap<String, PathBuf> = BTreeMap::new();
        for entry in &options.stage_external {
            let (rel, _) = parse_external_rel(&entry.rel)?;
            let dst = normalize(&copy.join(&rel));
            let copy_rel_in_stage = copy.strip_prefix(&stage_root).unwrap_or(&copy);
            let dst_rel_in_stage = dst.strip_prefix(&stage_root).unwrap_or(&dst);
            if !dst.starts_with(&stage_root)
                || dst == stage_root
                || copy.starts_with(&dst)
                || dst.starts_with(&copy)
                || paths_overlap_case_insensitive(copy_rel_in_stage, dst_rel_in_stage)
                || staged_destinations.iter().any(|prev| {
                    let prev_rel = prev.strip_prefix(&stage_root).unwrap_or(prev);
                    paths_overlap_case_insensitive(prev_rel, dst_rel_in_stage)
                })
            {
                bail!(
                    "--stage-external destination collides with the workspace copy or another staged path: {}",
                    entry.rel.display()
                );
            }
            for ancestor in dst_rel_in_stage.ancestors() {
                if ancestor.as_os_str().is_empty() {
                    continue;
                }
                let folded = ancestor.to_string_lossy().to_lowercase();
                if let Some(previous) = folded_ancestors.get(&folded)
                    && previous != ancestor
                {
                    bail!(
                        "--stage-external destinations differ only by case: {} and {}",
                        previous.display(),
                        ancestor.display()
                    );
                }
                folded_ancestors.insert(folded, ancestor.to_path_buf());
            }
            staged_destinations.push(dst.clone());
            let src = if entry.from.is_absolute() {
                entry.from.clone()
            } else {
                workspace.join(&entry.from)
            };
            copy_external_entry(
                &src,
                &dst,
                None,
                &work,
                &forbidden,
                &state,
                &mut BTreeSet::new(),
            )?;
        }
        prune(&stage_root, &state)?;
        if options.git_index {
            git_index::snapshot(&workspace, &copy)?;
        }
        let mut external_deps = BTreeSet::new();
        if !options.list {
            // Relative path dependencies that leave the workspace would point nowhere from the copy.
            let mut manifests: Vec<&Path> = metadata
                .packages
                .iter()
                .map(|p| p.manifest_path.as_path())
                .collect();
            let root_manifest = metadata.workspace_root.join("Cargo.toml");
            manifests.push(&root_manifest);
            for manifest in manifests {
                let Ok(canonical) = manifest.canonicalize() else {
                    continue;
                };
                let (Some(manifest_dir), Ok(relative)) =
                    (canonical.parent(), canonical.strip_prefix(&workspace))
                else {
                    continue;
                };
                let text = fs::read_to_string(&canonical)?;
                let (rewritten, externals) = absolutize_path_dependencies_with_externals(
                    &text,
                    manifest_dir,
                    &workspace,
                    &copy,
                )?;
                external_deps.extend(externals);
                if let Some(rewritten) = rewritten {
                    state.write(&copy.join(relative), &rewritten)?;
                }
            }
        }
        if let Some(catalogue) = catalogue {
            state.settle(&workspace)?;
            catalogue.ready.set(true);
        }
        return Ok(PreparedWorkCopy {
            workspace,
            work,
            work_lock,
            copy,
            state,
            external_deps,
        });
    }
    Ok(PreparedWorkCopy {
        workspace,
        work,
        work_lock,
        copy,
        state,
        external_deps: BTreeSet::new(),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_audit_phase(
    session: &Session,
    files: &[SourceFile],
    jobs: &[Job],
    results: &mut [JobResult],
    timeout_rechecks: &mut report::TimeoutRechecks,
    scratch: &Path,
    wanted: usize,
    workers: usize,
) -> Result<report::Audit> {
    let survivors: Vec<usize> = (0..jobs.len())
        .filter(|job| results[*job].survived.is_some())
        .collect();
    let chosen: Vec<usize> = spread(survivors.len(), wanted)
        .into_iter()
        .map(|nth| survivors[nth])
        .collect();
    session.note(&format!(
        "audit: running {} of {} surviving mutants against all tests",
        chosen.len(),
        survivors.len()
    ));
    let against_all: Vec<Job> = chosen
        .iter()
        .map(|job| Job {
            site: jobs[*job].site,
            mutation: jobs[*job].mutation,
            tests: (0..session.binaries.len()).map(|bin| (bin, None)).collect(),
        })
        .collect();
    let mut audit = report::Audit {
        sampled: chosen.len(),
        survivors: survivors.len(),
        ..report::Audit::default()
    };
    // Audit re-runs always execute live against all tests and bypass checkpoint caches.
    for (job, again) in
        chosen
            .iter()
            .zip(session.run_jobs(&against_all, workers, "audit mutants", None)?)
    {
        timeout_rechecks.include(&again);
        if again.unable || again.unconfirmed_timeout {
            audit.not_audited += 1;
            if again.external_kill {
                // A selective pass cannot settle an interrupted all-tests audit.
                results[*job] = again;
            }
        } else if audit_all_tests_disagrees(&again) {
            // The verdict of all tests is the one that counts.
            results[*job] = again;
            let site = files
                .iter()
                .find_map(|f| Some((f, f.sites.iter().find(|s| s.id == jobs[*job].site)?)));
            if let Some((file, site)) = site {
                audit
                    .disagreements
                    .push(report::location(&file.display, site));
            }
        }
    }
    if crate::interrupt::is_interrupted() {
        audit.trace_rerun_incomplete = true;
        return Ok(audit);
    }
    session.note("audit: recording the tests once more");
    // Sites that stayed in the build but are of no rule that was asked for.
    let muted: BTreeSet<u32> = (files.iter().flat_map(|file| &file.sites))
        .filter(|site| !session.rules.may_select(site))
        .map(|site| site.id)
        .collect();
    for (index, bin) in session.binaries.iter().enumerate() {
        if crate::interrupt::is_interrupted() {
            audit.trace_rerun_incomplete = true;
            break;
        }
        let path = scratch.join(format!("trace-{index}-audit.tsv"));
        let _ = fs::remove_file(&path);
        let trace_env = path.to_string_lossy().into_owned();
        let limit = Duration::from_secs(3600);
        let outcome = match run_binary(
            bin,
            None,
            &[("TMT_TRACE", &trace_env)],
            limit,
            RunOutput::Quiet,
            1,
        ) {
            Ok(outcome) => outcome,
            Err(err)
                if crate::interrupt::is_interrupted()
                    || crate::interrupt::is_interrupted_err(&err) =>
            {
                let _ = fs::remove_file(&path);
                audit.trace_rerun_incomplete = true;
                break;
            }
            Err(err) => return Err(err),
        };
        let mut again = Trace::parse(&fs::read_to_string(&path).unwrap_or_default());
        let _ = fs::remove_file(&path);
        let records = if muted.is_empty() {
            bin.trace.differences(&again)
        } else {
            let mut before = bin.trace.clone();
            for trace in [&mut before, &mut again] {
                trace.retain_sites(|site| !muted.contains(&site));
            }
            before.differences(&again)
        };
        if outcome != Outcome::Pass || records > 0 {
            audit.trace_differences.push(report::TraceDifference {
                binary: bin.name.clone(),
                records,
                rerun_failed: outcome != Outcome::Pass,
            });
        }
    }
    Ok(audit)
}

#[allow(clippy::too_many_arguments)]
fn run_effects_phase(
    session: &Session,
    files: &[SourceFile],
    jobs: &[Job],
    effect_jobs: &[(usize, usize)],
    scratch: &Path,
    workers: usize,
    budget: Option<u64>,
    findings: &mut [Finding],
) -> Result<()> {
    if budget == Some(0) {
        for &(index, _) in effect_jobs {
            if let Finding::AssertionGap {
                effects_missing, ..
            } = &mut findings[index]
            {
                *effects_missing = Some(report::EffectsMissing::Budget);
            }
        }
        return Ok(());
    }
    let started = Instant::now();
    // A budget beyond the clock's range is effectively unlimited.
    let deadline = budget.and_then(|seconds| started.checked_add(Duration::from_secs(seconds)));
    session.note(&format!("tracing {} surviving mutants", effect_jobs.len()));
    let sites: BTreeMap<u32, (&str, &Site)> = files
        .iter()
        .flat_map(|f| f.sites.iter().map(move |s| (s.id, (f.display.as_str(), s))))
        .collect();
    let traced = progress::track_effects(session.progress, effect_jobs.len(), |progress| {
        run_pool(effect_jobs.len(), workers, |index| {
            if budget.is_some_and(|seconds| started.elapsed().as_secs() >= seconds) {
                progress.complete(progress::Outcome::Unable);
                return Ok(Err(report::EffectsMissing::Budget));
            }
            let job = &jobs[effect_jobs[index].1];
            // What happens inside the mutated code itself is not an effect of it: deleting
            // a statement trivially stops the expressions in it from running.
            let mutated = sites.get(&job.site);
            let outside = |change: &Change| {
                let (Some((mutated_file, mutated)), Some((file, site))) =
                    (mutated, sites.get(&change.site()))
                else {
                    return true;
                };
                file != mutated_file || site.end <= mutated.start || mutated.end <= site.start
            };
            let traced = session.trace_job_until(
                job,
                scratch,
                workers.clamp(1, effect_jobs.len()),
                &outside,
                deadline,
            )?;
            progress.complete(match &traced {
                Ok(_) => progress::Outcome::Survived,
                Err(_) => progress::Outcome::Unable,
            });
            Ok(traced)
        })
    })?;
    for ((finding, job), changes) in effect_jobs.iter().zip(traced) {
        // A mutant whose traced run could not be compared gets no account of its effects
        // (saying that the tests reach the same code would be a guess), but the reason.
        let changes = match changes {
            Ok(changes) => changes,
            Err(missing) => {
                if let Finding::AssertionGap {
                    effects_missing, ..
                } = &mut findings[*finding]
                {
                    *effects_missing = Some(missing);
                }
                continue;
            }
        };
        if let Finding::AssertionGap {
            effects,
            effects_of,
            ..
        } = &mut findings[*finding]
        {
            *effects = describe_effects(&changes, &sites);
            *effects_of = sites
                .get(&jobs[*job].site)
                .map(|(_, site)| session.describe(site, jobs[*job].mutation));
        }
    }
    Ok(())
}

struct BaselineWriteContext<'a> {
    ws_package_prefix: &'a str,
    partial_scope: Option<&'a crate::baseline::PartialScope<'a>>,
    single_package_run: bool,
    /// The package is the only member of its workspace.
    sole_member: bool,
    note: &'a dyn Fn(&str),
}

#[allow(clippy::too_many_arguments)]
fn apply_suppressions_and_finish(
    options: &Options,
    files: &[SourceFile],
    report: &mut Report,
    finding_run_survivors: &[(usize, bool)],
    killed_by_loc: &BTreeMap<(String, usize, usize, &'static str), usize>,
    witness_evaluated_lines: &BTreeSet<(String, usize)>,
    checkpoint: Option<&Checkpoint>,
    write_ctx: &BaselineWriteContext<'_>,
) -> Result<()> {
    if crate::interrupt::is_interrupted() {
        report.interrupted = true;
        report.record_evaluation();
    }
    if !report.interrupted && !report.unreached.is_empty() {
        let unreached_locs: BTreeSet<(&str, usize, usize)> = report
            .unreached
            .iter()
            .map(|u| (u.file.as_str(), u.line, u.column))
            .collect();
        let skipped_locs: BTreeSet<(&str, usize, usize)> = report
            .skipped
            .iter()
            .map(|s| (s.at.file.as_str(), s.at.line, s.at.column))
            .collect();
        let files_with_findings: BTreeSet<&str> = report
            .findings
            .iter()
            .map(|f| f.at().file.as_str())
            .collect();
        for file in files {
            if file.sites.is_empty() || files_with_findings.contains(file.display.as_str()) {
                continue;
            }
            let mut unreached_in_file = 0usize;
            let mut all_unreached = true;
            for site in &file.sites {
                let key = (file.display.as_str(), site.line, site.column);
                if skipped_locs.contains(&key) || !options.rules.may_select(site) {
                    continue;
                }
                if unreached_locs.contains(&key) {
                    unreached_in_file += 1;
                } else {
                    all_unreached = false;
                    break;
                }
            }
            if all_unreached && unreached_in_file > 0 {
                report.unreached_files.push(file.display.clone());
            }
        }
    }
    let parsed_ignores: BTreeMap<&str, crate::baseline::ParsedLineIgnores> = files
        .iter()
        .map(|f| {
            (
                f.display.as_str(),
                crate::baseline::parse_line_ignores(&f.original),
            )
        })
        .collect();
    for (file, parsed) in &parsed_ignores {
        for warning in &parsed.warnings {
            match warning {
                crate::baseline::IgnoreWarning::EmptyScope { line } => {
                    eprintln!(
                        "tmt: warning: {}:{line}: empty `tmt:ignore[]` scope suppresses nothing (supported: input_gap, assertion_gap, survivor, @COL, or kind@COL)",
                        crate::report::sanitize_inline(file),
                    );
                }
                crate::baseline::IgnoreWarning::InvalidToken { line, token } => {
                    let hint = crate::baseline::suggest_ignore_scope(token)
                        .map(|s| {
                            format!("; did you mean `{}`?", crate::report::sanitize_inline(&s))
                        })
                        .unwrap_or_default();
                    eprintln!(
                        "tmt: warning: {}:{line}: unknown `tmt:ignore` scope `{}`{hint} (supported: input_gap, assertion_gap, survivor, @COL, or kind@COL)",
                        crate::report::sanitize_inline(file),
                        crate::report::sanitize_inline(token),
                    );
                }
            }
        }
    }
    let known = match &options.baseline {
        Some(path) => {
            let loaded = crate::baseline::load(path)?;
            loaded.validate_for_package(&report.package, path)?;
            Some(loaded)
        }
        None => None,
    };
    let before = report.findings.len();
    let mut after_inline: Vec<(Finding, usize, bool)> = Vec::with_capacity(before);
    let mut matched_entries: BTreeMap<(&str, usize), BTreeSet<(usize, usize)>> = BTreeMap::new();
    let mut suppressed_weakened = 0usize;
    for (finding, (run_survivors, is_weakened)) in report
        .findings
        .drain(..)
        .zip(finding_run_survivors.iter().copied())
    {
        let at = finding.at();
        let earlier = finding.earlier_survivors();
        if let Some((&file_key, parsed)) = parsed_ignores.get_key_value(at.file.as_str())
            && parsed.directives.get(&at.line).is_some_and(|ignore| {
                ignore.matches_finding(finding.kind(), at.column, finding.survivors())
                    || ignore.matches_finding(finding.kind(), at.column, &earlier)
            })
        {
            for entry in &parsed.entries {
                if entry.matches_finding(at.line, finding.kind(), at.column, finding.survivors())
                    || entry.matches_finding(at.line, finding.kind(), at.column, &earlier)
                {
                    matched_entries
                        .entry((file_key, entry.comment_line))
                        .or_default()
                        .insert((at.line, at.column));
                }
            }
            report.survivor_breakdown.suppressed += run_survivors;
            if is_weakened {
                suppressed_weakened += 1;
            }
        } else {
            after_inline.push((finding, run_survivors, is_weakened));
        }
    }
    // Warn about active `// tmt:ignore` directives that matched no findings on a line where
    // at least one site was evaluated (e.g. mutants are already killed or `@COL` missed),
    // or that matched a finding while also covering killed mutations at other columns.
    // Skip when interrupted, sharding, or when the run left mutants unevaluated/unbuilt.
    // Code that the build leaves out is no reason: its lines are not evaluated ones.
    if !report.interrupted
        && options.shard.is_none()
        // A comment is not out of date because this run is about other rules.
        && !options.rules.is_active()
        && report.mutants_not_evaluated == report.mutants_not_compiled
    {
        let mut available_by_line: BTreeMap<(&str, usize), BTreeSet<String>> = BTreeMap::new();
        for (finding, _, _) in &after_inline {
            let at = finding.at();
            available_by_line
                .entry((at.file.as_str(), at.line))
                .or_default()
                .insert(format!("{}@{}", finding.kind(), at.column));
        }
        let skipped_locs: BTreeSet<(&str, usize, usize)> = report
            .skipped
            .iter()
            .map(|s| (s.at.file.as_str(), s.at.line, s.at.column))
            .collect();
        let unreached_locs: BTreeSet<(&str, usize, usize)> = report
            .unreached
            .iter()
            .map(|u| (u.file.as_str(), u.line, u.column))
            .collect();
        for file in files {
            let Some(parsed) = parsed_ignores.get(file.display.as_str()) else {
                continue;
            };
            if parsed.entries.is_empty() {
                continue;
            }
            let mut evaluated_lines: BTreeSet<usize> = file
                .sites
                .iter()
                .chain(&file.rebuild_sites)
                .filter(|site| {
                    let key = (file.display.as_str(), site.line, site.column);
                    !skipped_locs.contains(&key) && !unreached_locs.contains(&key)
                })
                .map(|site| site.line)
                .collect();
            for (wfile, wline) in witness_evaluated_lines {
                if wfile == &file.display {
                    evaluated_lines.insert(*wline);
                }
            }
            for entry in &parsed.entries {
                if !entry.is_active() {
                    continue;
                }
                if let Some(matched_cols) =
                    matched_entries.get(&(file.display.as_str(), entry.comment_line))
                {
                    let other_killed: usize = killed_by_loc
                        .iter()
                        .filter(|((f, line, col, kind), _)| {
                            f == &file.display
                                && entry.matches(*line, kind, *col)
                                && !matched_cols.contains(&(*line, *col))
                        })
                        .map(|(_, count)| *count)
                        .sum();
                    if other_killed > 0 {
                        eprintln!(
                            "tmt: warning: {}:{}: `tmt:ignore` also covers {other_killed} killed mutation(s) at other column(s) (narrow with `// tmt:ignore[kind@COL]` to avoid hiding regressions)",
                            crate::report::sanitize_inline(&file.display),
                            entry.comment_line,
                        );
                    }
                    continue;
                }
                if entry
                    .target_lines
                    .iter()
                    .any(|line| evaluated_lines.contains(line))
                {
                    let covered_killed: usize = killed_by_loc
                        .iter()
                        .filter(|((f, line, col, kind), _)| {
                            f == &file.display && entry.matches(*line, kind, *col)
                        })
                        .map(|(_, count)| *count)
                        .sum();
                    let available_hint = entry
                        .target_lines
                        .iter()
                        .find_map(|line| {
                            available_by_line
                                .get(&(file.display.as_str(), *line))
                                .filter(|s| !s.is_empty())
                                .map(|selectors| {
                                    let list: Vec<&str> =
                                        selectors.iter().map(String::as_str).collect();
                                    format!("; available on line {line}: {}", list.join(", "))
                                })
                        })
                        .unwrap_or_default();
                    if covered_killed > 0 {
                        eprintln!(
                            "tmt: warning: {}:{}: `tmt:ignore` matched no findings on an evaluated line (covers {covered_killed} killed mutation(s); remove or narrow with `// tmt:ignore[kind@COL]`{available_hint})",
                            crate::report::sanitize_inline(&file.display),
                            entry.comment_line,
                        );
                    } else {
                        eprintln!(
                            "tmt: warning: {}:{}: `tmt:ignore` matched no findings on an evaluated line (mutants may already be killed or selector/column may not match{available_hint})",
                            crate::report::sanitize_inline(&file.display),
                            entry.comment_line,
                        );
                    }
                }
            }
        }
    }
    if crate::interrupt::is_interrupted() {
        report.interrupted = true;
        report.record_evaluation();
    }
    if !report.interrupted
        && let Some(path) = &options.write_baseline
    {
        let unignored: Vec<Finding> = after_inline.iter().map(|(f, _, _)| f.clone()).collect();
        let target = crate::baseline::WriteTarget {
            single_package: write_ctx
                .single_package_run
                .then_some(report.package.as_str()),
            sole_member: write_ctx.sole_member,
        };
        let written = crate::baseline::write_scoped_for(
            path,
            &report.package,
            write_ctx.ws_package_prefix,
            &unignored,
            write_ctx.partial_scope,
            target,
        );
        // A signal while the baseline waited for its lock: the report is still given,
        // only the baseline is left as it was.
        let summary = match written {
            Err(err) if crate::interrupt::is_interrupted_err(&err) => {
                report.interrupted = true;
                report.record_evaluation();
                crate::baseline::WriteSummary::default()
            }
            written => written?,
        };
        if summary.preserved > 0 || summary.removed > 0 {
            (write_ctx.note)(&format!(
                "baseline {}: {} entries written ({} preserved out of scope, {} resolved removed)",
                path.display(),
                summary.written,
                summary.preserved,
                summary.removed
            ));
        }
    }
    // `report.weakened` was made before any suppression: from here on it names only the
    // weakened findings that are still reported, so SARIF and JSON say what text does.
    let mut reported_weakened: Vec<report::Location> = Vec::new();
    for (finding, run_survivors, is_weakened) in after_inline {
        match known
            .as_ref()
            .map(|known| known.check_in_package(&report.package, &finding))
        {
            Some(crate::baseline::BaselineMatch::Suppressed) => {
                report.survivor_breakdown.suppressed += run_survivors;
                if is_weakened {
                    suppressed_weakened += 1;
                }
            }
            Some(crate::baseline::BaselineMatch::Mismatched { reason }) => {
                eprintln!(
                    "tmt: warning: baseline entry for `{}` did not match finding metadata ({}); not suppressing",
                    crate::report::sanitize_inline(&finding.at().id),
                    crate::report::sanitize_inline(&reason),
                );
                report.survivor_breakdown.reported += run_survivors;
                if is_weakened {
                    reported_weakened.push(finding.at().clone());
                }
                report.findings.push(finding);
            }
            Some(crate::baseline::BaselineMatch::NotFound) | None => {
                report.survivor_breakdown.reported += run_survivors;
                if is_weakened {
                    reported_weakened.push(finding.at().clone());
                }
                report.findings.push(finding);
            }
        }
    }
    report.suppressed = before - report.findings.len();
    report.weakened = reported_weakened;
    if let Some(wc) = report.weakened_checks.as_mut() {
        wc.weakened = report.weakened.len();
        wc.suppressed = suppressed_weakened;
    }
    if crate::interrupt::is_interrupted() {
        report.interrupted = true;
    }
    // Again: a run whose gaps are all accepted is known as whole only now.
    report.record_evaluation();
    if !report.interrupted
        && let Some(checkpoint) = checkpoint
    {
        checkpoint.finish_if_complete()?;
    }
    Ok(())
}

/// What the check of the tests as they were came to, before surviving mutants are run
/// against them (`--since`, weakened tests).
#[derive(Debug, Clone, PartialEq)]
enum EarlierPrecheck {
    /// Their build ended without the compiler judging the code; what was said.
    BuildFailed(String),
    /// The compiler refused them with the code as it is.
    Refused,
    /// They built, and none of them is in the narrowed selection of tests.
    NoneSelected,
    /// They built and ran on the code as it is.
    Ran(Outcome),
}

/// Why the weakened-test checks are skipped after `precheck`, with the note for the user;
/// `None` when they go on (the tests as they were pass on the code as it is).
fn earlier_skip(
    precheck: &EarlierPrecheck,
    has_production_changes: bool,
) -> Option<(report::WeakenedSkipReason, String)> {
    use report::WeakenedSkipReason as Skip;
    // Tests that do not build or fail on the code as it is were written for code that
    // changed since, unless nothing but tests changed.
    let failed = if has_production_changes {
        Skip::IncompatiblePreviousTests
    } else {
        Skip::PreviousTestsFailed
    };
    let skipping = "skipping weakened-test checks";
    Some(match precheck {
        EarlierPrecheck::BuildFailed(why) => (
            Skip::PreviousTestsUnable,
            format!("no binary of the tests as they were: {skipping}: {why}"),
        ),
        EarlierPrecheck::Refused => (
            failed,
            format!("the tests as they were do not build with the code as it is: {skipping}"),
        ),
        EarlierPrecheck::NoneSelected => (
            Skip::NoMatchingPreviousTests,
            format!("no earlier tests matched the requested test selection: {skipping}"),
        ),
        EarlierPrecheck::Ran(outcome) => {
            let reason = match outcome {
                Outcome::Pass => return None,
                Outcome::Fail => failed,
                Outcome::Timeout => Skip::PreviousTestsTimedOut,
                Outcome::Unable | Outcome::ExternalKill => Skip::PreviousTestsUnable,
            };
            (
                reason,
                format!("the tests as they were fail on the code as it is: {skipping}"),
            )
        }
    })
}

fn workspace_report_prefix(relative: &Path) -> String {
    let parts: Vec<_> = relative
        .components()
        .filter_map(|part| match part {
            std::path::Component::Normal(name) => Some(name.to_string_lossy()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("{}/", parts.join("/"))
    }
}

/// Where a directory is in its git repository: `crates/core/`, or nothing at the top
/// and outside of any. The files of a report are named from the package; this in front
/// of them names them from the repository, as a code-scanning service wants them.
fn repository_prefix(dir: &Path) -> String {
    let shown = git_index::user_repository(dir)
        .args(["rev-parse", "--show-prefix"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match shown {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        _ => String::new(),
    }
}

/// `wanted` of the numbers below `count`, spread evenly and the same every time; all of
/// them where there are no more.
fn spread(count: usize, wanted: usize) -> Vec<usize> {
    let wanted = wanted.min(count);
    (0..wanted).map(|nth| nth * count / wanted).collect()
}

/// A place in a file that findings can be at.
struct SitePlace {
    line: usize,
    column: usize,
    code: String,
    /// See `report::Origin::site`.
    site: String,
}

impl SitePlace {
    fn of(at: report::Location) -> Self {
        Self {
            line: at.line,
            column: at.column,
            code: at.code,
            site: at.origin.site,
        }
    }
}

/// What naming the findings of a file needs to know of it.
struct FilePlaces<'a> {
    display: &'a str,
    source: &'a str,
    lines: &'a scope::LineIndex,
    /// Every site of the file, whatever part of it was analysed.
    places: &'a [SitePlace],
}

impl FilePlaces<'_> {
    /// Notes where the code at `at` ends.
    fn mark_end(&self, at: &mut report::Location) {
        let offset = match at.origin.end {
            report::SiteEnd::Unknown => return,
            report::SiteEnd::Offset(offset) => Some(offset),
            report::SiteEnd::Length(length) => self
                .lines
                .offset_of(self.source, at.line, at.column)
                .map(|start| start + length),
        };
        at.end = offset
            .filter(|offset| self.source.is_char_boundary(*offset))
            .map(|offset| self.lines.position(self.source, offset));
    }
}

/// Gives every finding the item it is in and its name (`report::finding_id`), another one
/// for each. Which of several places with the same code in one item a finding is at is
/// counted over the sites of the file, not over the findings: a finding keeps its number
/// when the one before it is closed.
///
/// The same goes for the findings of one place (the values a body is replaced by, the
/// bounds of a `clamp`, expressions that are cut to the same code): the first site and the
/// first mutant there have the plain name, and the others one with a hash of what they are
/// (`report::finding_variant_id`), whichever of them are findings.
fn name_findings(findings: &mut [Finding], files: &[FilePlaces]) {
    let mut by_file: BTreeMap<String, Vec<&mut Finding>> = BTreeMap::new();
    for finding in findings {
        by_file
            .entry(finding.at().file.clone())
            .or_default()
            .push(finding);
    }
    let mut taken: HashSet<String> = HashSet::new();
    for file in files {
        let Some(findings) = by_file.remove(file.display) else {
            continue;
        };
        let items = instrument::named_items(file.source);
        let index = instrument::ItemIndex::new(&items);
        let item_at = |line, column| {
            file.lines
                .offset_of(file.source, line, column)
                .map_or("", |offset| index.at(offset))
        };
        let mut positions: BTreeMap<(&str, &str), Vec<(usize, usize)>> = BTreeMap::new();
        let mut sites: BTreeMap<(usize, usize, &str), Vec<&str>> = BTreeMap::new();
        for place in file.places {
            positions
                .entry((item_at(place.line, place.column), &place.code))
                .or_default()
                .push((place.line, place.column));
            let here = sites
                .entry((place.line, place.column, &place.code))
                .or_default();
            if !place.site.is_empty() && !here.contains(&place.site.as_str()) {
                here.push(&place.site);
            }
        }
        for places in positions.values_mut() {
            places.sort_unstable();
            places.dedup();
        }
        // Those that are not of a site, or not of one that is known: named last.
        let mut others: Vec<(&mut Finding, String)> = vec![];
        for finding in findings {
            let kind = finding.kind();
            let at = finding.at_mut();
            file.mark_end(at);
            let item = item_at(at.line, at.column);
            let nth = positions.get(&(item, &at.code)).map_or(0, |places| {
                places.partition_point(|&place| place < (at.line, at.column))
            });
            at.item = item.to_string();
            let shared = report::finding_id(kind, at, nth);
            let which = sites
                .get(&(at.line, at.column, at.code.as_str()))
                .and_then(|here| here.iter().position(|site| *site == at.origin.site));
            // `|` parts the pieces of a name: only one of the file itself could make the
            // names of two files the same.
            let parted = file.display.contains('|');
            let id = match which {
                Some(_) if parted => Some(report::finding_variant_id(
                    &shared,
                    &[file.display, &at.origin.site, &at.origin.mutant],
                )),
                Some(0) if at.origin.mutant.is_empty() => Some(shared.clone()),
                Some(_) => Some(report::finding_variant_id(
                    &shared,
                    &[&at.origin.site, &at.origin.mutant],
                )),
                None => None,
            };
            match id.filter(|id| taken.insert(id.clone())) {
                Some(id) => at.id = id,
                None => others.push((finding, shared)),
            }
        }
        for (finding, shared) in others {
            let survivors = finding.survivors().join("\n");
            let id = std::iter::once(shared.clone())
                .chain((0usize..).map(|n| {
                    let n = n.to_string();
                    report::finding_variant_id(&shared, &[&survivors, &n])
                }))
                .find(|id| !taken.contains(id))
                .expect("some number is free");
            taken.insert(id.clone());
            finding.at_mut().id = id;
        }
    }
}

/// The mutation that a change of the source text is, to describe it in the same words.
fn mutation_of(site: &Site, mutant: &instrument::SourceMutant) -> Mutation {
    match &site.kind {
        SiteKind::Cmp { .. } => plan::CmpOp::ALL
            .into_iter()
            .find(|op| op.symbol() == mutant.into)
            .map_or(Mutation::Negate, Mutation::Op),
        SiteKind::Arith { op, .. } => {
            if mutant.into.trim_end_matches('=') == op.swapped().symbol() {
                Mutation::ArithSwap
            } else {
                Mutation::ArithSwap2
            }
        }
        SiteKind::Guard { .. } => Mutation::Const(mutant.into == "true"),
        SiteKind::Logic { .. } => Mutation::LogicSwap,
        SiteKind::Not { .. } => Mutation::DropNot,
        SiteKind::Range { .. } | SiteKind::RangeContains { .. } => Mutation::RangeEnd,
        SiteKind::SliceEnd { .. } => Mutation::OtherEnd,
        SiteKind::StrAffix { .. } => Mutation::StrContains,
        SiteKind::StrReplace { .. } => Mutation::StrReplaceMultiplicity,
        SiteKind::Clamp { .. } => {
            if mutant.into.contains("lower") {
                Mutation::ClampDropLower
            } else {
                Mutation::ClampDropUpper
            }
        }
        SiteKind::Rounding { op, .. } => {
            if mutant.into == op.alt1().name() {
                Mutation::RoundAlt1
            } else {
                Mutation::RoundAlt2
            }
        }
        SiteKind::Quantifier { .. } => Mutation::QuantifierSwap,
        SiteKind::Position { .. } => Mutation::PositionSwap,
        SiteKind::SaturatingArith { .. } => Mutation::SaturatingSwap,
        SiteKind::StrTrim { op, .. } => {
            if mutant.into == op.alt1().name() {
                Mutation::TrimAlt1
            } else {
                Mutation::TrimAlt2
            }
        }
        SiteKind::StrCaseEq { .. } => Mutation::StrExactEq,
        SiteKind::Abs { .. } => Mutation::DropAbs,
        SiteKind::IterLimit { .. } => Mutation::IterLimitDrop,
        SiteKind::EndianSwap { .. } => Mutation::EndianSwap,
        SiteKind::BitCount { .. } => Mutation::BitCountSwap,
        SiteKind::LoopCtrl { .. } => Mutation::LoopCtrlSwap,
        SiteKind::LiteralSet { elements, .. } => {
            let idx = elements
                .iter()
                .position(|(elem, _, _)| elem == &mutant.into)
                .unwrap_or(0);
            Mutation::DropLiteralElem(idx as u8)
        }
        // The other kinds have one mutant of the source: a statement, an arm, a field or
        // a minus that is not there, a body that is another.
        _ => Mutation::Delete,
    }
}

/// The mutations a probe may have run that are the same change as a mutant of the source,
/// its own name first. A comparison is planned in other words than it is written in:
/// `a != b` for `a == b` is run as the negation, and on integers `a <= b` for `a < b` as
/// the bound moved by one.
///
/// `integers`: the operands are integers, which always have an order. For anything
/// else (a float can be NaN) the negation of `>=` is true where `<` is false, and is
/// not the same change.
fn mutations_like(site: &Site, mutant: &instrument::SourceMutant, integers: bool) -> Vec<Mutation> {
    let mut all = vec![mutation_of(site, mutant)];
    if let (SiteKind::Cmp { op, .. }, Mutation::Op(into)) = (&site.kind, all[0]) {
        let an_order_is_needed = matches!(op, plan::CmpOp::Le | plan::CmpOp::Ge);
        if into == op.negated() && (integers || !an_order_is_needed) {
            all.push(Mutation::Negate);
        }
        match (op, into) {
            (plan::CmpOp::Lt, plan::CmpOp::Le) | (plan::CmpOp::Ge, plan::CmpOp::Gt) => {
                all.push(Mutation::Shift(1))
            }
            (plan::CmpOp::Gt, plan::CmpOp::Ge) | (plan::CmpOp::Le, plan::CmpOp::Lt) => {
                all.push(Mutation::Shift(-1))
            }
            _ => {}
        }
    }
    all
}

/// The changes a surviving mutant causes, as up to three sentences. Changes that many
/// tests share are mentioned once.
fn describe_effects(
    changes: &BTreeMap<String, BTreeSet<Change>>,
    sites: &BTreeMap<u32, (&str, &Site)>,
) -> Vec<String> {
    let mut by_change: BTreeMap<&Change, Vec<&str>> = BTreeMap::new();
    for (test, found) in changes {
        for change in found {
            by_change.entry(change).or_default().push(test);
        }
    }
    if by_change.is_empty() {
        return vec![
            "with the mutant, these tests still reach the same code with the same outcomes, as far as that is recorded: they do not use its result, it is the same for their inputs, or what they assert holds for both".to_string(),
        ];
    }
    let mut out = vec![];
    for (change, tests) in by_change.iter().take(3) {
        let Some((file, site)) = sites.get(&change.site()) else {
            continue;
        };
        let code = report::location(file, site).code;
        let at = format!("{file}:{}", site.line);
        let who = if tests.is_empty() {
            continue;
        } else if let Some(first) = tests
            .iter()
            .copied()
            .find(|test| *test != crate::trace::UNKNOWN_TEST)
        {
            if tests.len() == 1 {
                report::code_span(first)
            } else {
                format!(
                    "{} (and {} more)",
                    report::code_span(first),
                    tests.len() - 1
                )
            }
        } else if tests.len() == 1 {
            "a test".to_string()
        } else {
            format!("a test (and {} more)", tests.len() - 1)
        };
        out.push(match change {
            Change::Returns { value, .. } => {
                format!(
                    "with the mutant, {who} gets {} from {} ({at})",
                    report::code_span(&value.to_string()),
                    report::code_span(&code)
                )
            }
            Change::NowRuns { .. } => format!(
                "with the mutant, {who} now runs {} ({at})",
                report::code_span(&code)
            ),
            Change::NoLongerRuns { .. } => {
                format!(
                    "with the mutant, {who} no longer runs {} ({at})",
                    report::code_span(&code)
                )
            }
            Change::NewOutcome { .. } => {
                format!(
                    "with the mutant, {who} takes {} ({at}) a way it did not before",
                    report::code_span(&code)
                )
            }
        });
    }
    if by_change.len() > 3 {
        out.push(format!("(and {} more such changes)", by_change.len() - 3));
    }
    out
}

/// `changes` with each file once, as first found.
fn distinct_changes(changes: Vec<UnevaluatedChange>) -> Vec<UnevaluatedChange> {
    let mut seen = HashSet::new();
    changes
        .into_iter()
        .filter(|change| seen.insert(change.path.clone()))
        .collect()
}

/// The entry for code that this build leaves out.
fn site_left_out(left_out: &LeftOut<'_>, file: &SourceFile, site: &Site) -> report::SkippedSite {
    report::SkippedSite::new(
        report::location(&file.display, site),
        file.lines.position(&file.original, site.end),
        report::SkipReason::SourceNotBuilt,
        Some(left_out.why(file)),
    )
}

/// Name the switches that were in a rejected probe. A source rebuild may
/// still compile those edits separately.
fn skipped_probe_diagnostic(site: &Site, reason: Option<&str>) -> Option<String> {
    let edit = match &site.kind {
        SiteKind::Body { value, .. } => {
            format!("body -> {}", report::code_span(&report::one_line(value)))
        }
        SiteKind::Guard { .. } => {
            let values = instrument::source_mutants(site)
                .into_iter()
                .map(|m| report::code_span(&m.into))
                .collect::<Vec<_>>();
            format!("guard -> {}", values.join(" or "))
        }
        SiteKind::Arm {
            guard: instrument::ArmGuard::Existing(..),
            ..
        } => "guard -> `false`".to_owned(),
        SiteKind::Arm { .. } => "remove arm".to_owned(),
        _ => return reason.map(str::to_owned),
    };
    Some(format!(
        "disabled probe ({edit}), related build diagnostic: {}",
        reason
            .filter(|r| !r.is_empty())
            .unwrap_or("probe did not compile")
    ))
}

#[test]
fn effects_budget_only_changes_trace_metadata() {
    let session = Session {
        rules: Default::default(),
        progress: false,
        serial_timeout_rechecks: false,
        package_dir: PathBuf::new(),
        binaries: vec![],
    };
    let jobs = [Job {
        site: 1,
        mutation: Mutation::Negate,
        tests: vec![],
    }];
    for (limit, missing) in [
        (Some(0), true),
        (Some(60), false),
        (Some(u64::MAX), false),
        (None, false),
    ] {
        let mut report = Report::default();
        report.findings.push(Finding::AssertionGap {
            at: Default::default(),
            survivors: vec!["negate".into()],
            tests: vec!["t".into()],
            effects: vec![],
            effects_of: None,
            effects_missing: None,
            witness: None,
            likely_equivalent: None,
        });
        let before = serde_json::to_value(&report.findings).unwrap();
        run_effects_phase(
            &session,
            &[],
            &jobs,
            &[(0, 0)],
            Path::new("."),
            1,
            limit,
            &mut report.findings,
        )
        .unwrap();
        assert!(report.has_open_gaps(false));
        let Finding::AssertionGap {
            effects,
            effects_missing,
            ..
        } = &mut report.findings[0]
        else {
            panic!()
        };
        // A completed trace describes even an empty change set.
        assert_eq!(effects.is_empty(), missing);
        effects.clear();
        assert_eq!(
            effects_missing.take(),
            missing.then_some(report::EffectsMissing::Budget)
        );
        assert_eq!(serde_json::to_value(&report.findings).unwrap(), before);
    }
}

// Only called for reserved scratch paths under the corresponding work lock.
fn clear_scratch(path: &Path) -> Result<()> {
    fn prepare(path: &Path) -> Result<()> {
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_dir() {
            bail!("expected a real scratch directory at {}", path.display());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode();
            if mode & 0o700 != 0o700 {
                fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700))?;
            }
        }
        #[cfg(not(unix))]
        if meta.permissions().readonly() {
            let mut permissions = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            fs::set_permissions(path, permissions)?;
        }
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                prepare(&entry.path())?;
            }
            #[cfg(not(unix))]
            owner_writable(&entry.path())?;
        }
        Ok(())
    }
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        result => {
            result?;
        }
    }
    prepare(path)?;
    fs::remove_dir_all(path)?;
    Ok(())
}

struct ScratchDir(PathBuf);

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = clear_scratch(&self.0);
    }
}

fn copy_build_cache(from: &Path, to: &Path) -> Result<()> {
    fn visit(from: &Path, to: &Path, src: &Path, dst: &Path) -> Result<()> {
        fs::create_dir(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == ".tmt-lock" || name == "tmp" {
                continue;
            }
            let path = to.join(name);
            let kind = entry.file_type()?;
            if kind.is_dir() {
                visit(&entry.path(), &path, src, dst)?;
            } else if kind.is_file() {
                copy_preserving_time(&entry.path(), &path)?;
            } else if kind.is_symlink() {
                let resolved = entry.path().canonicalize()?;
                let local = dst.join(resolved.strip_prefix(src)?);
                #[cfg(unix)]
                std::os::unix::fs::symlink(local, path)?;
                #[cfg(windows)]
                if resolved.is_dir() {
                    std::os::windows::fs::symlink_dir(local, path)?;
                } else {
                    std::os::windows::fs::symlink_file(local, path)?;
                }
                #[cfg(not(any(unix, windows)))]
                bail!("cannot copy cache link {}", path.display());
            } else {
                bail!("unsupported cache entry {}", entry.path().display());
            }
        }
        Ok(())
    }
    visit(from, to, &from.canonicalize()?, &std::path::absolute(to)?)?;
    fs::create_dir(to.join("tmp"))?;
    Ok(())
}

// Publish each completed result before waiting for any earlier candidate.
// Missing slots on interruption stay in place for the catalogue-order report.
fn ordered_source_results<T>(
    rx: std::sync::mpsc::Receiver<(usize, Result<T>)>,
    count: usize,
    mut publish: impl FnMut(usize, &T) -> Result<()>,
) -> Result<Vec<Option<T>>> {
    let mut slots: Vec<_> = (0..count).map(|_| None).collect();
    let mut failure = None;
    for (position, result) in rx {
        match result {
            Ok(value) => {
                publish(position, &value)?;
                slots[position] = Some(value);
            }
            Err(err)
                if crate::interrupt::is_interrupted()
                    || crate::interrupt::is_interrupted_err(&err) => {}
            Err(err) => {
                failure.get_or_insert(err);
            }
        }
    }
    if let Some(err) = failure
        && !crate::interrupt::is_interrupted()
    {
        return Err(err);
    }
    Ok(slots)
}

fn source_worker_limit(jobs: usize) -> usize {
    jobs.clamp(1, 4)
}

const SOURCE_MUTANTS_PER_WORKER: usize = 8;

fn source_worker_count(live: usize, jobs: usize) -> usize {
    (live / SOURCE_MUTANTS_PER_WORKER).clamp(1, source_worker_limit(jobs))
}

fn worker_relative(path: &Path, base: &Path) -> Result<PathBuf> {
    Ok(comparable_path(&std::path::absolute(path)?)
        .strip_prefix(comparable_path(&std::path::absolute(base)?))?
        .to_owned())
}

fn source_worker_binary(
    bin: &TestBinary,
    src: &Path,
    target: &Path,
    work: &Path,
) -> Result<TestBinary> {
    let source =
        |path: &Path| -> Result<PathBuf> { Ok(work.join("src").join(worker_relative(path, src)?)) };
    let exe = match bin.runner.executable() {
        Some(exe) => work.join("target").join(worker_relative(exe, target)?),
        None => PathBuf::new(),
    };
    let mut local = bin.with_executable(exe);
    local.cwd = source(&bin.cwd)?;
    local.marks = marks_dir(work)?;
    local.git_ceiling = work.to_owned();
    match &mut local.runner {
        Runner::Custom { wrapper, .. } | Runner::Isolated { wrapper, .. } => {
            *wrapper = wrapper.as_deref().map(source).transpose()?;
        }
        Runner::Doc {
            copy,
            target_dir,
            lint_cap,
            ..
        }
        | Runner::Nextest {
            copy,
            target_dir,
            lint_cap,
            ..
        } => {
            *copy = source(copy)?;
            *target_dir = work.join("target");
            *lint_cap = LintCap::for_directory(copy);
        }
        Runner::Exe(_) => {}
    }
    Ok(local)
}

#[cfg(test)]
mod tests;
