//! Test binary execution, timeouts, process group cleanup, baseline timing, and worker pool.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::propagation::{self};
use crate::trace::Trace;
use crate::work_lock::WorkLock;
use crate::{leftovers, progress, witness};

use super::*;

/// How a group of tests is started.
#[derive(Clone)]
pub(super) enum Runner {
    /// A libtest executable.
    Exe(PathBuf),
    /// A test target with a harness of its own (`harness = false`): run whole and without
    /// arguments, and judged by its exit status alone (see [`harness`]).
    Custom {
        exe: PathBuf,
        wrapper: Option<PathBuf>,
    },
    Isolated {
        exe: PathBuf,
        test: String,
        ignored: bool,
        wrapper: Option<PathBuf>,
    },
    Nextest {
        copy: PathBuf,
        target_dir: PathBuf,
        profile: Option<String>,
        packages: Vec<CargoPackageSpec>,
        opt_level: Option<u8>,
        flags: Vec<String>,
        lint_cap: LintCap,
    },
    /// The package's doc tests, through `cargo test --doc` in the working copy. rustdoc
    /// compiles them on every run, and they cannot be selected by name.
    Doc {
        copy: PathBuf,
        target_dir: PathBuf,
        package: CargoPackageSpec,
        opt_level: Option<u8>,
        flags: Vec<String>,
        lint_cap: LintCap,
    },
}

impl Runner {
    pub(super) fn executable(&self) -> Option<&Path> {
        match self {
            Self::Exe(exe) | Self::Isolated { exe, .. } | Self::Custom { exe, .. } => Some(exe),
            Self::Doc { .. } | Self::Nextest { .. } => None,
        }
    }

    fn wrapper(&self) -> Option<&Path> {
        match self {
            Self::Isolated { wrapper, .. } | Self::Custom { wrapper, .. } => wrapper.as_deref(),
            Self::Exe(_) | Self::Doc { .. } | Self::Nextest { .. } => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum BaselineTiming {
    Completed(Duration),
    StillRunning(Duration),
}

pub(super) fn explicit_timeout_conflict(
    timeout: Option<Duration>,
    baseline: Duration,
    selected_count: Option<usize>,
    test_count: usize,
) -> Option<Duration> {
    let entire_runner = selected_count.is_none_or(|count| count == test_count);
    timeout.filter(|&limit| entire_runner && baseline >= limit)
}

pub(super) type FilteredTimings =
    std::sync::Mutex<BTreeMap<(usize, Vec<String>), Option<Duration>>>;

#[derive(Debug, Default)]
pub(super) struct WrapperGraceCounter {
    exited: std::sync::atomic::AtomicUsize,
    expired: std::sync::atomic::AtomicUsize,
}

impl WrapperGraceCounter {
    pub(super) fn record_exited(&self) {
        self.exited
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub(super) fn record_expired(&self) {
        self.expired
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub(super) fn snapshot(&self) -> crate::report::WrapperGraceOutcomes {
        crate::report::WrapperGraceOutcomes {
            exited: self.exited.load(std::sync::atomic::Ordering::Relaxed),
            expired: self.expired.load(std::sync::atomic::Ordering::Relaxed),
        }
    }
}

pub(super) const PROPTEST_DISABLE_ENV: &str = "PROPTEST_DISABLE_FAILURE_PERSISTENCE";
pub(super) const TMT_KEEP_PROPTEST_PERSISTENCE_ENV: &str = "TMT_KEEP_PROPTEST_PERSISTENCE";

pub(super) fn keep_proptest_persistence_requested(setting: Option<std::ffi::OsString>) -> bool {
    setting.is_some_and(|value| !value.is_empty())
}

/// Returns true if a workspace-copy-relative path is a `proptest` regression file:
/// either under a `proptest-regressions` directory (`FileFailurePersistence::SourceParallel`)
/// or with the `.proptest-regressions` extension (`FileFailurePersistence::WithSource`).
pub(super) fn is_proptest_regression_rel(rel: &Path) -> bool {
    rel.components()
        .any(|part| part.as_os_str() == "proptest-regressions")
        || rel
            .extension()
            .is_some_and(|ext| ext == "proptest-regressions")
}

/// Returns true if any regular file under `copy_root` (without following symlinks)
/// is a `proptest` regression file.
pub(super) fn copy_has_proptest_regressions(copy_root: &Path) -> bool {
    let mut stack = vec![copy_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file()
                && path
                    .strip_prefix(copy_root)
                    .is_ok_and(is_proptest_regression_rel)
            {
                return true;
            }
        }
    }
    false
}

/// Returns true if any kept file under `copy_root` is a `proptest` regression file.
#[cfg(test)]
pub(super) fn scope_has_proptest_regressions(
    copy_root: &Path,
    kept_files: &HashSet<PathBuf>,
) -> bool {
    kept_files.iter().any(|path| {
        path.strip_prefix(copy_root)
            .is_ok_and(is_proptest_regression_rel)
    })
}

/// Whether `run_binary` should set `PROPTEST_DISABLE_FAILURE_PERSISTENCE=1` to avoid
/// accumulating mutant failure seeds in the isolated working copy.
///
/// Checks the entire workspace copy after build (not only the package directory) because
/// `FileFailurePersistence::SourceParallel` resolves above the package directory for
/// root-level `[lib] path = "lib.rs"` members and `build.rs` may generate regression files.
/// Disabled automatically when any existing regression file is present, when the parent
/// environment already sets `PROPTEST_DISABLE_FAILURE_PERSISTENCE`, or when
/// `TMT_KEEP_PROPTEST_PERSISTENCE` is set to a non-empty value (e.g. for custom
/// `FileFailurePersistence` paths).
pub(super) fn should_disable_proptest_persistence(
    has_existing_regressions: bool,
    parent_env_set: bool,
    keep_opt_out: bool,
) -> bool {
    !has_existing_regressions && !parent_env_set && !keep_opt_out
}

pub(super) struct TestBinary {
    pub(super) name: String,
    /// Directory the tests run in: their package's, as under `cargo test`.
    pub(super) cwd: PathBuf,
    /// Where the marks of its runs are made: a directory of this analysis alone.
    pub(super) marks: PathBuf,
    pub(super) git_ceiling: PathBuf,
    pub(super) work_lock: Option<Arc<WorkLock>>,
    /// The tests the binary contains, by the name libtest selects them with.
    pub(super) tests: BTreeSet<String>,
    pub(super) runner: Runner,
    /// How long the tests take when nothing is recorded: what a mutant is measured against.
    pub(super) baseline: Duration,
    /// A comparable measurement, with trace recording disabled.
    pub(super) untraced_baseline: Option<BaselineTiming>,
    pub(super) timeout_diagnostic: std::sync::Once,
    /// How long they took while recording.
    pub(super) traced: Duration,
    pub(super) timeout: Option<Duration>,
    pub(super) wrapper_grace: Duration,
    pub(super) wrapper_grace_counter: Option<Arc<WrapperGraceCounter>>,
    pub(super) report_slow: bool,
    pub(super) disable_proptest_persistence: bool,
    /// Concurrent baselines set a fixed libtest thread count for all later runs.
    pub(super) baseline_threads: Option<usize>,
    pub(super) filtered_timings: FilteredTimings,
    /// How long each test took while recording, where the output of libtest told.
    pub(super) test_times: std::sync::OnceLock<BTreeMap<String, Duration>>,
    pub(super) trace: Trace,
    pub(super) effects_baseline: std::sync::OnceLock<propagation::BaselineIndex>,
}

/// What is said of a test program that ran whole: which of its tests did is not known.
pub(super) fn all_tests_of(binary: &str) -> String {
    format!("all tests of {}", crate::report::code_span(binary))
}

impl TestBinary {
    /// What a finding calls the tests that reached its code. A program with a harness of
    /// its own, and one whose trace names no test (only threads of none), is named itself,
    /// as it is where a mutant passes all its tests.
    pub(super) fn names_of(&self, mut reaching: BTreeSet<String>) -> BTreeSet<String> {
        if reaching.is_empty() {
            return reaching;
        }
        reaching.remove(crate::trace::UNKNOWN_TEST);
        match &self.runner {
            Runner::Custom { .. } => BTreeSet::from([all_tests_of(&self.name)]),
            _ if !reaching.is_empty() => reaching,
            Runner::Isolated { test, .. } => BTreeSet::from([test.clone()]),
            _ => BTreeSet::from([all_tests_of(&self.name)]),
        }
    }

    pub(super) fn with_executable(&self, new_exe: PathBuf) -> Self {
        let runner = match &self.runner {
            Runner::Exe(_) => Runner::Exe(new_exe),
            Runner::Custom { wrapper, .. } => Runner::Custom {
                exe: new_exe,
                wrapper: wrapper.clone(),
            },
            Runner::Isolated {
                test,
                ignored,
                wrapper,
                ..
            } => Runner::Isolated {
                exe: new_exe,
                test: test.clone(),
                ignored: *ignored,
                wrapper: wrapper.clone(),
            },
            other => other.clone(),
        };
        Self {
            name: self.name.clone(),
            cwd: self.cwd.clone(),
            marks: self.marks.clone(),
            git_ceiling: self.git_ceiling.clone(),
            work_lock: self.work_lock.clone(),
            tests: self.tests.clone(),
            runner,
            baseline: self.baseline,
            untraced_baseline: self.untraced_baseline,
            timeout_diagnostic: std::sync::Once::new(),
            traced: self.traced,
            timeout: self.timeout,
            wrapper_grace: self.wrapper_grace,
            wrapper_grace_counter: self.wrapper_grace_counter.clone(),
            report_slow: self.report_slow,
            disable_proptest_persistence: self.disable_proptest_persistence,
            baseline_threads: self.baseline_threads,
            filtered_timings: Default::default(),
            test_times: Default::default(),
            trace: Trace::default(),
            effects_baseline: std::sync::OnceLock::new(),
        }
    }

    pub(super) fn mutant_limit(&self, baseline: Duration) -> Duration {
        self.timeout.unwrap_or_else(|| mutant_timeout(baseline))
    }

    /// The time limit of a run of a mutant while `sharing` of them run at the same time.
    ///
    /// The first timeout beside others is no verdict: the mutant is run again with the
    /// whole limit, if timeouts are rechecked. The first run of the tests can therefore
    /// be given up early. Not with a limit of the user's, nor with a runner whose own work
    /// (cargo's, a wrapper's) is part of the time.
    pub(super) fn limit_under_mutant(
        &self,
        filter: Option<&[String]>,
        sharing: usize,
        rechecks: bool,
    ) -> Result<Option<Duration>> {
        if self.invalid_filter(filter, sharing) {
            return Ok(None);
        }
        if sharing > 1 && rechecks && self.limit_is_ours() {
            let estimate = filter
                .filter(|names| !names.is_empty())
                .and_then(|names| {
                    let times = self.test_times.get()?;
                    names.iter().try_fold(Duration::ZERO, |total, name| {
                        Some(total.saturating_add(*times.get(name)?))
                    })
                })
                .unwrap_or(self.baseline);
            return Ok(Some(provisional_timeout(estimate.min(self.baseline))));
        }
        self.filtered_limit(filter, sharing)
    }

    /// Whether the time limit is this program's to set and all of it is the tests' own: it
    /// is not the user's, and no work of cargo or of a wrapper is part of the time.
    fn limit_is_ours(&self) -> bool {
        let bare = match self.runner {
            Runner::Exe(_) | Runner::Isolated { .. } | Runner::Custom { .. } => {
                self.runner.wrapper().is_none()
            }
            Runner::Doc { .. } | Runner::Nextest { .. } => false,
        };
        bare && self.timeout.is_none()
    }

    /// Whether a run that was stopped at `limit`, one thread of which had computed for
    /// `used`, had what a run by itself would have had. That thread did not wait, for a lock
    /// or a port that another mutant holds or for a processor: it computed for the
    /// whole time. The time of all threads together would not tell: two that compute for
    /// half of the time and then wait have the same sum.
    pub(super) fn spent_its_limit(&self, limit: Duration, used: Option<Duration>) -> bool {
        self.limit_is_ours() && used.is_some_and(|used| used >= limit)
    }

    /// Whether a mutant that was stopped at `limit` is taken for one that computes for ever.
    ///
    /// Of a run that confirms, this decides whether the timeout counts:
    /// [`Self::spent_its_limit`], and nothing less.
    ///
    /// Of a first run, it only says whether the mutant is run again beside one other instead
    /// of alone, so being wrong costs time and no verdict. That run shared `cores` with the
    /// others of the campaign: with as many jobs as cores there are two test threads for each,
    /// and an endless loop computes for half of the time. So the time it waited for a
    /// processor counts too, and where that is not known, less than the whole limit is asked
    /// for. One that holds much memory is run alone in any case.
    pub(super) fn computed_all_along(
        &self,
        attempt: Attempt,
        limit: Duration,
        usage: &cpu_time::Usage,
        cores: usize,
    ) -> bool {
        if attempt.confirming {
            return self.spent_its_limit(limit, usage.computed);
        }
        if usage.resident.is_some_and(|bytes| bytes >= MUCH_MEMORY) {
            return false;
        }
        // Where two mutants have too few cores as well, one that computed for less now would
        // not compute all the time then either, and would have to be run a third time.
        if self.processor_share(cores, 2) < 1.0 {
            return self.spent_its_limit(limit.mul_f64(SPENT), usage.computed);
        }
        if usage.wanted.is_some() {
            return self.spent_its_limit(limit.mul_f64(SPENT), usage.wanted);
        }
        let part = (SPENT * self.processor_share(cores, attempt.sharing)).max(LEAST_SPENT);
        self.limit_is_ours()
            && usage
                .computed
                .is_some_and(|computed| computed >= limit.mul_f64(part))
    }

    /// The part of a core that there is for each test thread while `sharing` mutants run.
    fn processor_share(&self, cores: usize, sharing: usize) -> f64 {
        let threads = match self.runner {
            Runner::Isolated { .. } => 1,
            _ => self
                .baseline_threads
                .unwrap_or_else(|| test_threads(cores, sharing)),
        };
        (cores as f64 / (threads * sharing).max(1) as f64).min(1.0)
    }

    pub(super) fn warn_timeout_conflict(&self, filter: Option<&[String]>) {
        // The initial timing can include tracing or tests outside this filter.
        let Some(limit) = explicit_timeout_conflict(
            self.timeout,
            self.baseline,
            filter.map(<[String]>::len),
            self.tests.len(),
        ) else {
            return;
        };
        self.timeout_diagnostic.call_once(|| {
            let timing = self.untraced_baseline.or_else(|| {
                let started = Instant::now();
                // Bound the check by the original traced run. If it times
                // out, exclude time spent stopping it from the lower bound.
                match run_binary(self, None, &[], self.traced, RunOutput::Quiet, 1) {
                    Ok(Outcome::Pass) => Some(BaselineTiming::Completed(started.elapsed())),
                    Ok(Outcome::Timeout) => Some(BaselineTiming::StillRunning(self.traced)),
                    _ => None,
                }
            });
            let (elapsed, message) = match timing {
                Some(BaselineTiming::Completed(elapsed)) => (elapsed, "took"),
                Some(BaselineTiming::StillRunning(elapsed)) => (elapsed, "was still running after"),
                None => return,
            };
            if elapsed >= limit {
                eprintln!(
                    "tmt: warning: unmutated baseline for `{}` {message} {:.3}s, meeting or exceeding --timeout {}",
                    crate::report::sanitize_inline(&self.name),
                    elapsed.as_secs_f64(),
                    limit.as_secs()
                );
            }
        });
    }

    /// The test threads that libtest is given while `sharing` binaries run.
    fn libtest_threads(&self, sharing: usize) -> usize {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        self.baseline_threads
            .unwrap_or_else(|| test_threads(cores, sharing))
    }

    /// None means the subset could not run on its own. Use the whole binary instead.
    pub(super) fn filtered_limit(
        &self,
        filter: Option<&[String]>,
        sharing: usize,
    ) -> Result<Option<Duration>> {
        let baseline = if self.timeout.is_none()
            && self.baseline >= SLOW_TRACE
            && matches!(self.runner, Runner::Exe(_))
        {
            self.check_filter(filter, sharing)?
        } else {
            Some(self.baseline)
        };
        Ok(baseline.map(|time| self.mutant_limit(time)))
    }

    pub(super) fn invalid_filter(&self, filter: Option<&[String]>, sharing: usize) -> bool {
        filter.is_some_and(|names| {
            self.filtered_timings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&(self.libtest_threads(sharing), names.to_vec()))
                == Some(&None)
        })
    }

    /// Serialize validation so concurrent failures share a completed result only.
    pub(super) fn check_filter(
        &self,
        filter: Option<&[String]>,
        sharing: usize,
    ) -> Result<Option<Duration>> {
        let Some(names) =
            filter.filter(|names| !names.is_empty() && names.len() < self.tests.len())
        else {
            return Ok(Some(self.baseline));
        };
        let key = (self.libtest_threads(sharing), names.to_vec());
        let mut timings = self
            .filtered_timings
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(timing) = timings.get(&key) {
            return Ok(*timing);
        }
        let started = Instant::now();
        let outcome = run_binary(
            self,
            Some(names),
            &[],
            self.mutant_limit(self.baseline),
            RunOutput::Quiet,
            sharing,
        )?;
        let timing = if outcome == Outcome::Pass {
            Some(started.elapsed())
        } else {
            eprintln!(
                "tmt: warning: unmutated test subset for `{}` did not pass; running all tests",
                crate::report::sanitize_inline(&self.name)
            );
            None
        };
        timings.insert(key, timing);
        Ok(timing)
    }
}

#[derive(Debug, PartialEq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    Pass,
    Fail,
    Timeout,
    /// The run gave up: it could not go on as the mutant it was started with.
    Unable,
    /// The test process was killed from outside the driver.
    ExternalKill,
}

impl From<Outcome> for progress::Outcome {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Pass => Self::Survived,
            Outcome::Fail => Self::Failed,
            Outcome::Timeout => Self::TimedOut,
            Outcome::Unable | Outcome::ExternalKill => Self::Unable,
        }
    }
}

/// Tests to pass to the binary, or `None` for "run everything".
///
/// A name that is not one of the binary's tests comes from a thread the test named
/// itself; passing it to libtest would select nothing and "pass". Such observations
/// belong to some unknown test, like those of unnamed threads.
pub(super) fn test_filter(
    tests: &BTreeSet<String>,
    known: &BTreeSet<String>,
) -> Option<Vec<String>> {
    if tests.len() > MAX_TEST_FILTERS || !tests.iter().all(|t| known.contains(t)) {
        None
    } else {
        Some(tests.iter().cloned().collect())
    }
}

/// Names of the tests in libtest's `--list --format terse` output.
pub(super) fn parse_test_list(stdout: &str) -> BTreeSet<String> {
    stdout
        .lines()
        .filter_map(|line| line.strip_suffix(": test"))
        .map(str::to_string)
        .collect()
}

/// Runs `command` in its own process group (on Unix), collecting stdout and stderr while
/// remaining responsive to `SIGINT` / `SIGTERM`. If interrupted, stops and reaps the child
/// process group before returning [`crate::interrupt::Interrupted`].
pub(crate) fn output_interruptible(command: &mut Command) -> Result<std::process::Output> {
    output_within(command, None)
}

/// [`output_interruptible`], for a command that is stopped, and has failed, if it runs for
/// longer than `limit`.
pub(super) fn output_within(
    command: &mut Command,
    limit: Option<Duration>,
) -> Result<std::process::Output> {
    crate::interrupt::check()?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    die_with_parent(command);

    let mut child = command.spawn()?;
    let group = child.id();
    let mut stdout = PipeReader::spawn(child.stdout.take());
    let mut stderr = PipeReader::spawn(child.stderr.take());
    let mut exited: Option<(std::process::ExitStatus, Instant)> = None;
    let started = Instant::now();
    loop {
        if crate::interrupt::is_interrupted() {
            // Once the command was reaped, its number may be another process's: only
            // its helpers are left, and they are not this run's to stop.
            if exited.is_none() {
                stop_for_interrupt(&mut child, group, false, crate::interrupt::INTERRUPT_GRACE);
            }
            return Err(crate::interrupt::Interrupted.into());
        }
        stdout.receive(Duration::from_millis(50), |_| {})?;
        stderr.receive(Duration::ZERO, |_| {})?;
        if exited.is_none() {
            exited = child.try_wait()?.map(|status| (status, Instant::now()));
        }
        if let Some(limit) = limit.filter(|limit| exited.is_none() && started.elapsed() >= *limit) {
            kill_test_group(group);
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "it did not end within {}s (`--baseline-timeout`)",
                limit.as_secs_f64()
            );
        }
        if let Some((status, at)) = exited {
            if stdout.ended && stderr.ended {
                return Ok(std::process::Output {
                    status,
                    stdout: stdout.bytes,
                    stderr: stderr.bytes,
                });
            }
            if at.elapsed() >= PIPE_GRACE {
                return Err(OutputKeptOpen(kept_open(
                    "the command",
                    &String::from_utf8_lossy(&stderr.bytes),
                ))
                .into());
            }
        }
    }
}

/// How long the output of a command that has ended may stay open: a process it started
/// (in a group of its own, which is not stopped with it) can keep it open for ever.
pub(super) const PIPE_GRACE: Duration = Duration::from_secs(5);

/// The failure of a command whose output did not end with it (`kept_open`): for a build,
/// a build that failed, not an error of the campaign.
#[derive(Debug)]
pub(crate) struct OutputKeptOpen(pub(crate) String);

impl std::fmt::Display for OutputKeptOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OutputKeptOpen {}

pub(super) fn output_kept_open(err: &anyhow::Error) -> Option<String> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<OutputKeptOpen>())
        .map(|kept| kept.0.clone())
}

/// What a command whose output did not end with it is told by.
pub(super) fn kept_open(what: &str, stderr: &str) -> String {
    format!(
        "{what} ended, but a process it started kept its output open for more than {}s; \
         what it said so far:\n{stderr}",
        PIPE_GRACE.as_secs()
    )
}

/// A pipe read to its end on a thread of its own, a chunk at a time, and handed out
/// line by line.
///
/// The thread is never waited for. A process that outlives the command (in a group of
/// its own, which is not stopped with it) can keep the pipe open for as long as it
/// lives; the thread then stays blocked in `read`, holding its end of the pipe, until
/// that process closes it or this one ends. What was read so far, an unended last line
/// included, is all there is.
pub(super) struct PipeReader {
    chunks: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    /// All that was read, in order.
    pub(super) bytes: Vec<u8>,
    /// Where the line not yet handed out starts in `bytes`.
    line_start: usize,
    /// How far `bytes` was searched for a line end: each byte is searched once.
    search_from: usize,
    /// How many bytes were searched in all (for the tests).
    #[cfg(test)]
    pub(super) scanned: usize,
    /// The pipe reached its end (or there was none).
    pub(super) ended: bool,
}

impl PipeReader {
    /// How much is read from the pipe at once.
    const CHUNK: usize = 64 << 10;
    /// The most that one `receive` takes: a loop that reads also watches the command,
    /// however fast it writes.
    pub(super) const MOST_AT_ONCE: usize = 16 * Self::CHUNK;

    pub(super) fn spawn(pipe: Option<impl std::io::Read + Send + 'static>) -> Self {
        let (send, chunks) = std::sync::mpsc::channel();
        let ended = pipe.is_none();
        if let Some(mut pipe) = pipe {
            std::thread::spawn(move || {
                loop {
                    let mut chunk = vec![0; Self::CHUNK];
                    match pipe.read(&mut chunk) {
                        Ok(0) => return,
                        Ok(read) => {
                            chunk.truncate(read);
                            if send.send(Ok(chunk)).is_err() {
                                return;
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(err) => {
                            let _ = send.send(Err(err));
                            return;
                        }
                    }
                }
            });
        }
        Self {
            chunks,
            bytes: Vec::new(),
            line_start: 0,
            search_from: 0,
            #[cfg(test)]
            scanned: 0,
            ended,
        }
    }

    /// Takes what was read so far, up to `MOST_AT_ONCE`, waiting up to `wait` for the
    /// first of it; `each` sees the lines it completes, and the last line at the end.
    pub(super) fn receive(
        &mut self,
        wait: Duration,
        mut each: impl FnMut(&[u8]),
    ) -> std::io::Result<()> {
        use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
        if self.ended {
            std::thread::sleep(wait);
            return Ok(());
        }
        let mut next = match self.chunks.recv_timeout(wait) {
            Ok(chunk) => Some(chunk),
            Err(RecvTimeoutError::Timeout) => return Ok(()),
            Err(RecvTimeoutError::Disconnected) => None,
        };
        let mut taken = 0;
        loop {
            match next {
                Some(chunk) => {
                    let chunk = chunk?;
                    taken += chunk.len();
                    self.bytes.extend_from_slice(&chunk);
                    while let Some(at) = self.bytes[self.search_from..]
                        .iter()
                        .position(|&byte| byte == b'\n')
                    {
                        #[cfg(test)]
                        {
                            self.scanned += at + 1;
                        }
                        let end = self.search_from + at + 1;
                        each(&self.bytes[self.line_start..end]);
                        self.line_start = end;
                        self.search_from = end;
                    }
                    #[cfg(test)]
                    {
                        self.scanned += self.bytes.len() - self.search_from;
                    }
                    self.search_from = self.bytes.len();
                }
                None => {
                    self.ended = true;
                    if self.line_start < self.bytes.len() {
                        each(&self.bytes[self.line_start..]);
                        self.line_start = self.bytes.len();
                        self.search_from = self.bytes.len();
                    }
                    return Ok(());
                }
            }
            if taken + Self::CHUNK > Self::MOST_AT_ONCE {
                return Ok(());
            }
            next = match self.chunks.try_recv() {
                Ok(chunk) => Some(chunk),
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => None,
            };
        }
    }
}

/// The names of the tests a libtest binary has (`--list --format terse`), the ignored
/// ones with `ignored`. With `strict`, a listing that fails is an error; otherwise it is
/// no tests. One that does not end within `limit` is an error either way: a harness that is
/// not libtest's may answer to one list and hang on the other.
pub(super) fn list_tests(
    exe: &Path,
    cwd: &Path,
    work: &Path,
    ignored: bool,
    strict: bool,
    lock: Option<&WorkLock>,
    limit: Duration,
) -> Result<BTreeSet<String>> {
    let mut command = Command::new(exe);
    isolate_copy_command(&mut command, work);
    if let Some(lock) = lock {
        lock.retain_for(&mut command);
    }
    command.args(["--list", "--format", "terse"]);
    if ignored {
        command.arg("--ignored");
    }
    command.current_dir(cwd).env("CARGO_MANIFEST_DIR", cwd);
    let listing = output_within(&mut command, Some(limit))
        .with_context(|| format!("listing tests of {}", exe.display()))?;
    if !listing.status.success() {
        if !strict {
            return Ok(BTreeSet::new());
        }
        bail!(
            "listing tests of {} failed: {}",
            exe.display(),
            String::from_utf8_lossy(&listing.stderr)
        );
    }
    Ok(parse_test_list(&String::from_utf8_lossy(&listing.stdout)))
}

/// What a program with a harness of its own prints for these arguments, if it succeeds
/// within `limit`. It may run its tests instead, so it is stopped and cleaned up after
/// like a run of them. One that does not end leaves the verdict to the baseline.
pub(super) fn ask_harness(
    exe: &Path,
    args: &[&str],
    cwd: &Path,
    work: &Path,
    lock: Option<&WorkLock>,
    limit: Duration,
) -> Result<Option<String>> {
    static ASKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    crate::interrupt::check()?;
    let mut command = Command::new(exe);
    isolate_copy_command(&mut command, work);
    if let Some(lock) = lock {
        lock.retain_for(&mut command);
    }
    command
        .args(args)
        .current_dir(cwd)
        .env("CARGO_MANIFEST_DIR", cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    die_with_parent(&mut command);
    let mut watch = leftovers::Watch::new(reserve_file(&marks_dir(work)?, "asked", &ASKED)?);
    let mut child = match watch.spawn(&mut command) {
        Ok(child) => child,
        Err(error) => {
            watch.finish(true);
            return Err(error).with_context(|| format!("listing tests of {}", exe.display()));
        }
    };
    let group = child.id();
    let mut stdout = PipeReader::spawn(child.stdout.take());
    let started = Instant::now();
    let mut interrupted = false;
    let ended: Result<bool> = loop {
        if crate::interrupt::is_interrupted() {
            stop_for_interrupt(&mut child, group, false, crate::interrupt::INTERRUPT_GRACE);
            interrupted = true;
            break Err(crate::interrupt::Interrupted.into());
        }
        if let Err(error) = stdout.receive(Duration::from_millis(5), |_| {}) {
            break Err(error.into());
        }
        match try_reap_child(&mut child, group, true) {
            Ok(Some(status)) => break Ok(status.success()),
            Ok(None) if started.elapsed() < limit => {}
            Ok(None) => {
                kill_test_group(group);
                let _ = child.kill();
                let _ = child.wait();
                break Ok(false);
            }
            Err(error) => break Err(error.into()),
        }
    };
    if ended.is_err() && !interrupted {
        kill_test_group(group);
        let _ = child.kill();
        let _ = child.wait();
    }
    leftovers::count(&watch.finish(!interrupted && leftovers::leave()));
    if !ended? {
        return Ok(None);
    }
    // What it wrote is in the pipe. A process it left may hold the pipe open: then what it
    // wrote is not known to be all.
    let since = Instant::now();
    while !stdout.ended && since.elapsed() < PIPE_GRACE {
        stdout.receive(Duration::from_millis(5), |_| {})?;
    }
    Ok(stdout
        .ended
        .then(|| String::from_utf8_lossy(&stdout.bytes).into_owned()))
}

/// Lists the runnable tests selected by `cargo nextest list` (excluding ignored tests).
#[allow(clippy::too_many_arguments)]
pub(super) fn list_nextest_tests(
    copy: &Path,
    target_dir: &Path,
    profile: Option<&str>,
    opt_level: Option<u8>,
    flags: &[String],
    lint_cap: &LintCap,
    git_ceiling: &Path,
    work_lock: Option<&WorkLock>,
) -> Result<BTreeSet<String>> {
    let mut cmd = Command::new("cargo");
    cmd.args([
        "nextest",
        "list",
        "--list-type",
        "full",
        "--message-format",
        "terse",
        "--color",
        "never",
    ]);
    if let Some(profile) = profile {
        cmd.args(["--profile", profile]);
    }
    cmd.args(flags)
        .current_dir(copy)
        .env("CARGO_TARGET_DIR", target_dir)
        .env("CARGO_BUILD_BUILD_DIR", target_dir)
        .envs(profile_env_for(opt_level, copy));
    lint_cap.apply(&mut cmd);
    isolate_copy_command(&mut cmd, git_ceiling);
    if let Some(lock) = work_lock {
        lock.retain_for(&mut cmd);
    }
    let output = output_interruptible(&mut cmd).context("listing tests with cargo nextest")?;
    if !output.status.success() {
        return Ok(BTreeSet::new());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// What makes cargo build the tests (and what they depend on) at an optimisation level.
/// Overflow checks and debug assertions stay as the profile has them.
pub(super) fn profile_env(opt_level: Option<u8>) -> Vec<(&'static str, String)> {
    // Without the command's working directory we cannot rule out explicit debug settings.
    profile_env_with(opt_level, |_| true)
}

pub(super) fn profile_env_for(
    opt_level: Option<u8>,
    workspace_root: &Path,
) -> Vec<(&'static str, String)> {
    let mut dev = false;
    let mut test = false;
    for file in ["Cargo.toml", ".cargo/config.toml", ".cargo/config"] {
        let text = match fs::read_to_string(workspace_root.join(file)) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return profile_env(opt_level),
        };
        let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
            return profile_env(opt_level);
        };
        if let Some(profiles) = doc.get("profile") {
            let explicit = |name: &str| profiles.get(name).and_then(|p| p.get("debug")).is_some();
            dev |= explicit("dev");
            test |= explicit("test");
        }
    }
    profile_env_with(opt_level, |key| {
        std::env::var_os(key).is_some()
            || match key {
                "CARGO_PROFILE_DEV_DEBUG" => dev,
                "CARGO_PROFILE_TEST_DEBUG" => test,
                _ => false,
            }
    })
}

pub(super) fn profile_env_with(
    opt_level: Option<u8>,
    configured: impl Fn(&str) -> bool,
) -> Vec<(&'static str, String)> {
    let mut env = opt_level.map_or(vec![], |level| {
        vec![
            ("CARGO_PROFILE_DEV_OPT_LEVEL", level.to_string()),
            ("CARGO_PROFILE_TEST_OPT_LEVEL", level.to_string()),
        ]
    });
    for key in ["CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG"] {
        if !configured(key) {
            env.push((key, "line-tables-only".to_owned()));
        }
    }
    env
}

/// A trace run longer than this is followed by a run without recording, for the timing.
pub(super) const SLOW_TRACE: Duration = Duration::from_secs(2);

pub(super) fn mutant_timeout(baseline: Duration) -> Duration {
    Duration::from_secs(5) + baseline * 5
}

/// Scheduling heuristic only. Confirming a timeout requires the entire CPU budget.
const SPENT: f64 = 0.9;

/// The least part of its limit that a first run has to compute for, however many share the
/// cores, to be taken for one that computed whenever it could.
const LEAST_SPENT: f64 = 0.25;

/// A test program that holds this much memory (in bytes) when its first run is stopped is not
/// run again beside another. An endless loop that also collects something goes on to fill the
/// memory of the machine, which two of them do in half the time.
pub(super) const MUCH_MEMORY: u64 = 256 << 20;

/// The limit of a first run that decides nothing if it times out.
pub(super) fn provisional_timeout(baseline: Duration) -> Duration {
    Duration::from_secs(1) + baseline * 5
}

pub(super) const TEST_POLL_INITIAL: Duration = Duration::from_micros(250);
pub(super) const TEST_POLL_CAP: Duration = Duration::from_millis(5);

pub(super) fn waiting_names(names: &[String]) -> String {
    const LIMIT: usize = 5;
    let mut selected = names
        .iter()
        .take(LIMIT)
        .map(|name| crate::report::sanitize_inline(name))
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > LIMIT {
        selected.push_str(&format!(" ... (+{} more)", names.len() - LIMIT));
    }
    selected
}

/// Short-running tests often finish before the old polling interval. Back off for
/// longer runs so they do not pay for frequent exit and failure-output checks.
pub(super) fn next_test_poll(delay: &mut Duration, remaining: Duration) -> Duration {
    let wait = (*delay).min(remaining);
    *delay = (*delay * 2).min(TEST_POLL_CAP);
    wait
}

/// When baselines run concurrently, use one budget throughout the campaign,
/// including serial rechecks and jobs running at higher concurrency.
pub(super) fn baseline_thread_count(
    cores: usize,
    baseline: usize,
    mutants: usize,
) -> Option<usize> {
    (baseline > 1).then(|| test_threads(cores, baseline.max(mutants)))
}

/// The test threads of one test binary when `sharing` of them run at the same time: its
/// share of the cores. Never fewer than two, because the harness runs the tests of a
/// single thread on the main thread, where they have no name to be told apart by.
pub(super) fn test_threads(cores: usize, sharing: usize) -> usize {
    (cores / sharing.max(1)).max(2)
}

pub(super) enum RunOutput<'a> {
    Quiet,
    FirstFailure,
    Capture(&'a fs::File),
}

// The progress counter is absent in the final report and changes between retries.
fn nextest_test_id(text: &str) -> &str {
    let text = text.trim();
    if let Some((counter, id)) = text.strip_prefix('(').and_then(|s| s.split_once(')'))
        && let Some((done, total)) = counter.split_once('/')
        && done.trim().parse::<usize>().is_ok()
        && total.trim().parse::<usize>().is_ok()
    {
        return id.trim();
    }
    text
}

fn nextest_failure(mut output: impl BufRead) -> std::io::Result<Outcome> {
    use std::io::Read as _;
    const MAX_LINE: u64 = 64 * 1024;
    let mut bytes = Vec::new();
    let mut capture_indent = None;
    // A final-status replay can supply a missing reason for the same attempt.
    // A later attempt supersedes both the status and the reason.
    let mut failures = BTreeMap::new();
    let mut current = None;
    let mut timed_out = false;
    let mut summary = false;
    loop {
        bytes.clear();
        let len = output
            .by_ref()
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut bytes)?;
        if len == 0 {
            break;
        }
        if len as u64 > MAX_LINE {
            // A suffix of an overlong line cannot start a new status.
            if bytes.last() != Some(&b'\n') {
                output.skip_until(b'\n')?;
            }
            current = None;
            continue;
        }
        let raw = String::from_utf8_lossy(&bytes);
        let line = raw.trim_start();
        let indent = raw.len() - line.len();
        let line = line.trim_end();
        // Empty lines are part of the capture. Even a right-aligned status
        // can be printed by a test, so wait for an actual dedent or divider.
        if line.is_empty() || capture_indent.is_some_and(|start| indent > start) {
            continue;
        }
        capture_indent = None;
        if line.starts_with("stdout ─") || line.starts_with("stderr ─") {
            capture_indent = Some(indent);
            current = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("Summary [") {
            current = None;
            summary = true;
            timed_out |= rest.split_once(" timed out").is_some_and(|(prefix, _)| {
                prefix
                    .split_whitespace()
                    .next_back()
                    .and_then(|n| n.parse::<usize>().ok())
                    .is_some_and(|n| n > 0)
            });
            continue;
        }
        if let Some((label, rest)) = line.split_once(" [")
            && let Some((_, text)) = rest.split_once(']')
        {
            let (attempt, status) = label
                .strip_prefix("TRY ")
                .and_then(|s| s.trim_start().split_once(' '))
                .and_then(|(n, status)| Some((n.parse::<usize>().ok()?, status.trim())))
                .unwrap_or((0, label));
            let id = nextest_test_id(text);
            current = None;
            if id.is_empty() {
                continue;
            }
            let outcome = match status {
                "TIMEOUT" | "TMT" => Outcome::Timeout,
                "KILL" | "SIGKILL" => Outcome::ExternalKill,
                "ABORT" | "XFAIL" => Outcome::Unable,
                "FAIL" | "FAIL + LEAK" | "LEAK-FAIL" | "FL+LK" | "LKFAIL" | "FLKY-FL" => {
                    Outcome::Fail
                }
                // Retry labels abbreviate Unix signals, e.g. TRY 2 ABRT.
                "ABRT" | "ALRM" | "BUS" | "FPE" | "HUP" | "ILL" | "INT" | "PIPE" | "QUIT"
                | "SEGV" | "SYS" | "TERM" | "TRAP" | "USR1" | "USR2" | "XCPU" | "XFSZ" => {
                    Outcome::Fail
                }
                signal
                    if signal.starts_with("SIG")
                        && signal.len() > 3
                        && signal
                            .bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) =>
                {
                    Outcome::Fail
                }
                "PASS" | "FLAKY" => {
                    failures.remove(id);
                    continue;
                }
                _ => continue,
            };
            let entry = failures.entry(id.to_owned()).or_insert((attempt, outcome));
            if attempt > entry.0 {
                *entry = (attempt, outcome);
            } else if attempt < entry.0 && !(summary && attempt == 0) {
                continue;
            } else if outcome == Outcome::ExternalKill {
                entry.1 = outcome;
            }
            current = Some(id.to_owned());
        } else if (line.starts_with("(test aborted with signal 9:")
            || line.starts_with("process didn't exit successfully (signal: 9, SIGKILL"))
            && let Some(entry) = current.as_ref().and_then(|id| failures.get_mut(id))
        {
            entry.1 = Outcome::ExternalKill;
        }
    }
    let has = |kind| failures.values().any(|&(_, outcome)| outcome == kind);
    Ok(if has(Outcome::Fail) {
        Outcome::Fail
    } else if has(Outcome::ExternalKill) {
        Outcome::ExternalKill
    } else if has(Outcome::Timeout) || timed_out {
        Outcome::Timeout
    } else {
        Outcome::Unable
    })
}

pub(super) fn nextest_outcome(code: Option<i32>, output: Option<impl BufRead>) -> Result<Outcome> {
    match code {
        Some(0) => Ok(Outcome::Pass),
        Some(100) => Ok(output
            .and_then(|log| nextest_failure(log).ok())
            .unwrap_or(Outcome::Unable)),
        // Other exit codes indicate infrastructure errors or no selected tests.
        _ => bail!("cargo nextest failed outside a test (exit code {code:?})"),
    }
}

pub(super) fn run_binary(
    bin: &TestBinary,
    tests: Option<&[String]>,
    env: &[(&str, &str)],
    timeout: Duration,
    output: RunOutput<'_>,
    sharing: usize,
) -> Result<Outcome> {
    run_binary_timed(
        bin,
        tests,
        env,
        timeout,
        output,
        sharing,
        &mut RunStats::default(),
    )
}

#[derive(Default)]
pub(super) struct RunStats {
    pub(super) usage: cpu_time::Usage,
}

/// `used`: what a run that is stopped at its limit has used by then, where it is known.
pub(super) fn run_binary_timed(
    bin: &TestBinary,
    tests: Option<&[String]>,
    env: &[(&str, &str)],
    timeout: Duration,
    output: RunOutput<'_>,
    sharing: usize,
    used: &mut RunStats,
) -> Result<Outcome> {
    crate::interrupt::check()?;
    let threads = bin.libtest_threads(sharing);
    static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let unable_mark = reserve_file(&bin.marks, "unable", &RUNS)?;

    let through = |wrapper: Option<&Path>, exe: &Path| match wrapper {
        Some(wrapper) => {
            let mut cmd = Command::new(wrapper);
            cmd.arg(exe);
            cmd
        }
        None => Command::new(exe),
    };
    let mut cmd = match &bin.runner {
        Runner::Custom { exe, wrapper } => {
            let mut cmd = through(wrapper.as_deref(), exe);
            cmd.current_dir(&bin.cwd)
                .env("CARGO_MANIFEST_DIR", &bin.cwd);
            cmd
        }
        Runner::Exe(exe) => {
            let mut cmd = Command::new(exe);
            // With one test thread libtest runs tests on the main thread, and the runtime
            // could no longer tell which test it is in.
            cmd.arg(format!("--test-threads={threads}"));
            if let Some(tests) = tests {
                cmd.arg("--exact").args(tests);
            }
            cmd.current_dir(&bin.cwd)
                .env("CARGO_MANIFEST_DIR", &bin.cwd);
            cmd
        }
        Runner::Isolated {
            exe,
            test,
            ignored,
            wrapper,
        } => {
            let mut cmd = through(wrapper.as_deref(), exe);
            cmd.args(["--exact", "--test-threads=1", test]);
            if *ignored {
                cmd.arg("--ignored");
            }
            cmd.current_dir(&bin.cwd)
                .env("CARGO_MANIFEST_DIR", &bin.cwd);
            cmd
        }
        Runner::Nextest {
            copy,
            target_dir,
            profile,
            packages,
            opt_level,
            flags,
            lint_cap,
        } => {
            let mut cmd = Command::new("cargo");
            cmd.args([
                "nextest",
                "run",
                "--no-tests=fail",
                "--color",
                "never",
                "--status-level=fail",
                "--final-status-level=fail",
                // Keep baseline diagnostics after the status stream. Mutant logs
                // only need reporter output, never arbitrary captured test text.
                if matches!(output, RunOutput::Capture(_)) {
                    "--failure-output=final"
                } else {
                    "--failure-output=never"
                },
                "--success-output=never",
            ]);
            if let Some(profile) = profile {
                cmd.args(["--profile", profile]);
            }
            cmd.args(nextest_flags(packages, copy, flags))
                .current_dir(copy)
                .env("CARGO_TARGET_DIR", target_dir)
                .env("CARGO_BUILD_BUILD_DIR", target_dir)
                .envs(profile_env_for(*opt_level, copy));
            lint_cap.apply(&mut cmd);
            cmd
        }
        Runner::Doc {
            copy,
            target_dir,
            package,
            opt_level,
            flags,
            lint_cap,
        } => {
            let mut cmd = Command::new("cargo");
            cmd.args(["test", "--doc", "-p", &package.at(copy)])
                .args(flags)
                .current_dir(copy)
                .env("CARGO_TARGET_DIR", target_dir)
                .env("CARGO_BUILD_BUILD_DIR", target_dir)
                .envs(profile_env_for(*opt_level, copy));
            lint_cap.apply(&mut cmd);
            cmd
        }
    };
    isolate_copy_command(&mut cmd, &bin.git_ceiling);
    if let Some(lock) = &bin.work_lock {
        lock.retain_for(&mut cmd);
    }
    cmd.env_remove("TMT_TRACE")
        .env_remove("TMT_MUTANT")
        .env_remove("TMT_TEST")
        .env_remove("TMT_DRIVER")
        .env_remove(witness::OUTPUT_ENV)
        .env("TMT_UNABLE", &unable_mark);
    if bin.disable_proptest_persistence
        && std::env::var_os(PROPTEST_DISABLE_ENV).is_none()
        && !keep_proptest_persistence_requested(std::env::var_os(TMT_KEEP_PROPTEST_PERSISTENCE_ENV))
    {
        cmd.env(PROPTEST_DISABLE_ENV, "1");
    }
    if env.iter().any(|(name, _)| *name == "TMT_TRACE") {
        // Tells the test binary started here from the programs its tests start, which
        // inherit the trace: only the former may keep lines back until it exits.
        cmd.env("TMT_DRIVER", std::process::id().to_string());
    }
    cmd.envs(env.iter().copied()).stdin(Stdio::null());
    if let Runner::Isolated { test, .. } = &bin.runner {
        cmd.env("TMT_TEST", test);
    }
    let nextest = matches!(bin.runner, Runner::Nextest { .. });
    let mut output_to_watch = None;
    let mut nextest_log_path: Option<PathBuf> = None;
    let mut nextest_capture_file: Option<fs::File> = None;
    match output {
        RunOutput::Capture(file) => {
            if nextest {
                nextest_capture_file = Some(file.try_clone()?);
            }
            cmd.stdout(file.try_clone()?).stderr(file.try_clone()?);
        }
        // Not the output of a harness of its own: a line of it that looks like a failure
        // of libtest need not be one.
        RunOutput::FirstFailure
            if !nextest
                && !matches!(bin.runner, Runner::Isolated { .. } | Runner::Custom { .. }) =>
        {
            // A regular file has a readable end even if a descendant keeps stdout.
            // Reuse the per-run marker, whose contents are never interpreted by probes.
            let writer = fs::OpenOptions::new().append(true).open(&unable_mark)?;
            output_to_watch = Some(FailureOutput::new(fs::File::open(&unable_mark)?));
            cmd.stdout(writer).stderr(Stdio::null());
        }
        RunOutput::Quiet | RunOutput::FirstFailure if nextest => {
            let log_path = reserve_file(&bin.marks, "nextest", &RUNS)?;
            let writer = fs::OpenOptions::new().append(true).open(&log_path)?;
            cmd.stdout(Stdio::null()).stderr(writer);
            nextest_log_path = Some(log_path);
        }
        RunOutput::Quiet | RunOutput::FirstFailure => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    // Its own process group, so that a timeout can stop whatever the tests started too.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    die_with_parent(&mut cmd);
    // What the tests leave running outside their group is found by a file they pass on.
    let mut watch = leftovers::Watch::new(reserve_file(&bin.marks, "held", &RUNS)?);
    let mut child = match watch.spawn(&mut cmd) {
        Ok(child) => child,
        Err(error) => {
            watch.finish(true);
            let _ = release_mark(&unable_mark);
            if let Some(path) = &nextest_log_path {
                let _ = release_mark(path);
            }
            return Err(error).with_context(|| format!("starting the tests of `{}`", bin.name));
        }
    };
    let group = child.id();
    let mut exit_waiter = ExitWaiter::new(group);
    let kill = |child: &mut std::process::Child| {
        if nextest {
            // Nextest creates a process group per test. Let its signal handler
            // forward SIGTERM and reap those groups before we return.
            stop_nextest(child, Duration::from_secs(12));
            return;
        }
        kill_test_group(group);
        let _ = child.kill();
        let _ = child.wait();
    };
    let mut reaped_for_interrupt = false;
    let started = Instant::now();
    let mut delay = TEST_POLL_INITIAL;
    let mut waiting_reported = false;
    let running_mutant = env.iter().any(|(key, _)| *key == "TMT_MUTANT")
        || matches!(output, RunOutput::FirstFailure);
    let result: Result<Outcome> = (|| loop {
        if crate::interrupt::is_interrupted() {
            stop_for_interrupt(
                &mut child,
                group,
                nextest,
                crate::interrupt::INTERRUPT_GRACE,
            );
            reaped_for_interrupt = true;
            return Err(crate::interrupt::Interrupted.into());
        }
        let cleanup_group = matches!(bin.runner, Runner::Isolated { .. } | Runner::Custom { .. })
            || output_to_watch.is_some();
        if let Some(status) = try_reap_child(&mut child, group, cleanup_group)? {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                // Our timeout and first-failure stops take separate paths below.
                if status.signal() == Some(9) {
                    if let Some(watch) = &mut output_to_watch
                        && watch.drain_failed()?
                    {
                        return Ok(Outcome::Fail);
                    }
                    return Ok(Outcome::ExternalKill);
                }
            }
            if nextest {
                let log = if status.code() != Some(100) {
                    None
                } else if let Some(path) = nextest_log_path.as_deref() {
                    fs::File::open(path).ok()
                } else {
                    nextest_capture_file.take().and_then(|mut file| {
                        use std::io::Seek as _;
                        file.rewind().ok()?;
                        Some(file)
                    })
                };
                return nextest_outcome(status.code(), log.map(BufReader::new));
            }
            return Ok(if status.success() {
                Outcome::Pass
            } else {
                Outcome::Fail
            });
        }
        if output_to_watch
            .as_mut()
            .map(FailureOutput::failed)
            .transpose()?
            .unwrap_or(false)
        {
            kill(&mut child);
            return Ok(Outcome::Fail);
        }
        let elapsed = started.elapsed();
        if bin.report_slow
            && running_mutant
            && !waiting_reported
            && elapsed >= Duration::from_secs(5).min(timeout / 2)
        {
            let selected = tests
                .filter(|names| !names.is_empty())
                .map(waiting_names)
                .unwrap_or_else(|| crate::report::sanitize_inline(&bin.name));
            eprintln!(
                "tmt: waiting for mutant tests `{selected}` (limit {:.2}s)",
                timeout.as_secs_f64()
            );
            waiting_reported = true;
        }
        // tmt:ignore at exactly the limit either is right, and no test can stop the clock there
        if elapsed >= timeout {
            used.usage = cpu_time::Usage::of(group);
            if cfg!(unix) && !bin.wrapper_grace.is_zero() && bin.runner.wrapper().is_some() {
                signal_test_group(group, 15);
                let began = Instant::now();
                let mut exited_in_grace = false;
                let mut interrupt_began: Option<Instant> = None;
                loop {
                    if matches!(try_reap_child(&mut child, group, true), Ok(Some(_))) {
                        exited_in_grace = true;
                        break;
                    }
                    if crate::interrupt::force_kill_requested() {
                        break;
                    }
                    let grace_rem = bin.wrapper_grace.saturating_sub(began.elapsed());
                    if grace_rem.is_zero() {
                        break;
                    }
                    let wait_rem = if crate::interrupt::is_interrupted() {
                        let first_at = *interrupt_began.get_or_insert_with(Instant::now);
                        let int_rem =
                            crate::interrupt::INTERRUPT_GRACE.saturating_sub(first_at.elapsed());
                        if int_rem.is_zero() {
                            break;
                        }
                        grace_rem.min(int_rem)
                    } else {
                        grace_rem
                    };
                    std::thread::sleep(Duration::from_millis(10).min(wait_rem));
                }
                if !exited_in_grace
                    && matches!(try_reap_child(&mut child, group, true), Ok(Some(_)))
                {
                    exited_in_grace = true;
                }
                if !exited_in_grace {
                    kill(&mut child);
                }
                if crate::interrupt::is_interrupted() {
                    reaped_for_interrupt = true;
                    return Err(crate::interrupt::Interrupted.into());
                }
                if let Some(counter) = &bin.wrapper_grace_counter {
                    if exited_in_grace {
                        counter.record_exited();
                    } else {
                        counter.record_expired();
                    }
                }
                return Ok(Outcome::Timeout);
            }
            kill(&mut child);
            return Ok(Outcome::Timeout);
        }
        // tmt:ignore without the pause the loop only looks more often: the verdict is the same
        let remaining = timeout - elapsed;
        let wait = if output_to_watch.is_none() && exit_waiter.is_event_driven() {
            if bin.report_slow && running_mutant && !waiting_reported {
                let slow_at = Duration::from_secs(5).min(timeout / 2);
                remaining.min(
                    slow_at
                        .saturating_sub(elapsed)
                        .max(Duration::from_millis(1)),
                )
            } else {
                remaining
            }
        } else {
            next_test_poll(&mut delay, remaining)
        };
        exit_waiter.wait(wait);
    })();
    // tmt:ignore only Windows needs the file closed before the mark is removed, and these tests are for Unix
    drop(output_to_watch);
    // Stop the runner before sweeping leftovers so a live child is never still holding
    // the watch lock when the sweep begins.
    if result.is_err() {
        if !reaped_for_interrupt {
            kill(&mut child);
        }
        let _ = release_mark(&unable_mark);
    }
    if let Some(path) = &nextest_log_path {
        let _ = release_mark(path);
    }
    // The run is over, whichever way: what it started and did not stop is stopped now.
    let leave_leftovers = if reaped_for_interrupt {
        false
    } else {
        leftovers::leave()
    };
    leftovers::count(&watch.finish(leave_leftovers));
    let outcome = result?;

    // Whatever the tests made of it, a run that left the mark was not the mutant's. The
    // mark alone says so: a status is the tests' to choose, and one of them may well end
    // with the runtime's when it finds a mutant out.
    if release_mark(&unable_mark)? {
        // The runtime's inability to apply the mutation takes precedence.
        return Ok(Outcome::Unable);
    }
    Ok(outcome)
}

pub(super) struct FailureOutput {
    pub(super) file: fs::File,
    pub(super) line: Vec<u8>,
    pub(super) discarded: bool,
}

/// Event-driven child exit waiter (`kqueue` on macOS, `pidfd_open` + `poll` on Linux,
/// falling back to `std::thread::sleep` on other platforms or unsupported kernels).
struct ExitWaiter {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fd: Option<std::os::fd::OwnedFd>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    exited: bool,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    wake_registered: bool,
}

impl ExitWaiter {
    #[cfg(target_os = "macos")]
    fn new(pid: u32) -> Self {
        use std::os::fd::{FromRawFd, OwnedFd};
        const EVFILT_PROC: i16 = -5;
        const EV_ADD: u16 = 0x0001;
        const EV_ONESHOT: u16 = 0x0010;
        const NOTE_EXIT: u32 = 0x8000_0000;
        const F_SETFD: std::ffi::c_int = 2;
        const FD_CLOEXEC: std::ffi::c_int = 1;
        const ESRCH: i32 = 3;

        #[repr(C)]
        struct Kevent {
            ident: usize,
            filter: i16,
            flags: u16,
            fflags: u32,
            data: isize,
            udata: *mut std::ffi::c_void,
        }
        #[repr(C)]
        struct Timespec {
            tv_sec: isize,
            tv_nsec: isize,
        }
        unsafe extern "C" {
            fn kqueue() -> std::ffi::c_int;
            fn fcntl(fd: std::ffi::c_int, cmd: std::ffi::c_int, ...) -> std::ffi::c_int;
            fn kevent(
                kq: std::ffi::c_int,
                changelist: *const Kevent,
                nchanges: std::ffi::c_int,
                eventlist: *mut Kevent,
                nevents: std::ffi::c_int,
                timeout: *const Timespec,
            ) -> std::ffi::c_int;
        }
        // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
        let raw = unsafe { kqueue() };
        if raw < 0 {
            return Self {
                fd: None,
                exited: false,
                wake_registered: false,
            };
        }
        // SAFETY: `raw` is a valid newly opened kqueue descriptor owned by `fd`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // Prevent concurrent child spawns from inheriting the kqueue descriptor.
        unsafe { fcntl(raw, F_SETFD, FD_CLOEXEC) };
        let change = Kevent {
            ident: pid as usize,
            filter: EVFILT_PROC,
            flags: EV_ADD | EV_ONESHOT,
            fflags: NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let zero = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `change` and `zero` are valid pointers for a 1-element registration.
        let rc = unsafe { kevent(raw, &change, 1, std::ptr::null_mut(), 0, &zero) };
        if rc == 0 {
            let mut wake_registered = false;
            if let Some(wake_fd) = crate::interrupt::wake_read_fd() {
                const EVFILT_READ: i16 = -1;
                let wake_change = Kevent {
                    ident: wake_fd as usize,
                    filter: EVFILT_READ,
                    flags: EV_ADD,
                    fflags: 0,
                    data: 0,
                    udata: std::ptr::null_mut(),
                };
                // SAFETY: `wake_change` and `zero` are valid stack structs.
                wake_registered =
                    unsafe { kevent(raw, &wake_change, 1, std::ptr::null_mut(), 0, &zero) } == 0;
            }
            Self {
                fd: Some(fd),
                exited: false,
                wake_registered,
            }
        } else if std::io::Error::last_os_error().raw_os_error() == Some(ESRCH) {
            Self {
                fd: None,
                exited: true,
                wake_registered: false,
            }
        } else {
            Self {
                fd: None,
                exited: false,
                wake_registered: false,
            }
        }
    }

    #[cfg(all(
        target_os = "linux",
        any(
            all(target_arch = "x86_64", target_pointer_width = "64"),
            target_arch = "aarch64",
            target_arch = "x86",
            target_arch = "riscv64"
        )
    ))]
    fn new(pid: u32) -> Self {
        use std::os::fd::{FromRawFd, OwnedFd};
        const SYS_PIDFD_OPEN: std::ffi::c_long = 434;
        const ESRCH: i32 = 3;
        unsafe extern "C" {
            fn syscall(num: std::ffi::c_long, ...) -> std::ffi::c_long;
        }
        let Ok(raw_pid) = std::ffi::c_int::try_from(pid) else {
            return Self {
                fd: None,
                exited: false,
                wake_registered: false,
            };
        };
        // SAFETY: `pidfd_open(pid, 0)` returns a new O_CLOEXEC fd or -1.
        let raw = unsafe { syscall(SYS_PIDFD_OPEN, raw_pid, 0 as std::ffi::c_uint) };
        if raw >= 0 {
            // SAFETY: `raw` is a newly created valid pidfd owned by this struct.
            let fd = unsafe { OwnedFd::from_raw_fd(raw as std::os::fd::RawFd) };
            Self {
                fd: Some(fd),
                exited: false,
                wake_registered: crate::interrupt::wake_read_fd().is_some(),
            }
        } else if std::io::Error::last_os_error().raw_os_error() == Some(ESRCH) {
            Self {
                fd: None,
                exited: true,
                wake_registered: false,
            }
        } else {
            Self {
                fd: None,
                exited: false,
                wake_registered: false,
            }
        }
    }

    #[cfg(not(any(
        target_os = "macos",
        all(
            target_os = "linux",
            any(
                all(target_arch = "x86_64", target_pointer_width = "64"),
                target_arch = "aarch64",
                target_arch = "x86",
                target_arch = "riscv64"
            )
        )
    )))]
    fn new(_pid: u32) -> Self {
        #[cfg(target_os = "linux")]
        {
            Self {
                fd: None,
                exited: false,
                wake_registered: false,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {}
        }
    }

    fn is_event_driven(&self) -> bool {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            self.fd.is_some() || self.exited
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            false
        }
    }

    #[cfg(target_os = "macos")]
    fn wait(&mut self, duration: Duration) {
        use std::os::fd::AsRawFd;
        if self.exited {
            // `NOTE_EXIT` can fire slightly before `waitpid(WNOHANG)` sees the zombie;
            // yield briefly rather than busy-spinning.
            std::thread::sleep(duration.min(TEST_POLL_INITIAL));
            return;
        }
        let Some(fd) = &self.fd else {
            sleep_interruptible(duration);
            return;
        };
        #[repr(C)]
        struct Kevent {
            ident: usize,
            filter: i16,
            flags: u16,
            fflags: u32,
            data: isize,
            udata: *mut std::ffi::c_void,
        }
        #[repr(C)]
        struct Timespec {
            tv_sec: isize,
            tv_nsec: isize,
        }
        unsafe extern "C" {
            fn kevent(
                kq: std::ffi::c_int,
                changelist: *const Kevent,
                nchanges: std::ffi::c_int,
                eventlist: *mut Kevent,
                nevents: std::ffi::c_int,
                timeout: *const Timespec,
            ) -> std::ffi::c_int;
        }
        let mut ev = Kevent {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let bounded = if self.wake_registered {
            duration
        } else {
            duration.min(Duration::from_millis(50))
        };
        let ts = Timespec {
            tv_sec: bounded.as_secs().min(isize::MAX as u64) as isize,
            tv_nsec: bounded.subsec_nanos() as isize,
        };
        const EVFILT_PROC: i16 = -5;
        // SAFETY: `ev` and `ts` are valid stack structs for a 1-event wait.
        let rc = unsafe { kevent(fd.as_raw_fd(), std::ptr::null(), 0, &mut ev, 1, &ts) };
        if rc > 0 && ev.filter == EVFILT_PROC {
            self.exited = true;
        }
    }

    #[cfg(target_os = "linux")]
    fn wait(&mut self, duration: Duration) {
        use std::os::fd::AsRawFd;
        if self.exited {
            return;
        }
        let Some(fd) = &self.fd else {
            sleep_interruptible(duration);
            return;
        };
        const POLLIN: std::ffi::c_short = 0x0001;
        #[repr(C)]
        struct PollFd {
            fd: std::ffi::c_int,
            events: std::ffi::c_short,
            revents: std::ffi::c_short,
        }
        unsafe extern "C" {
            fn poll(
                fds: *mut PollFd,
                nfds: std::ffi::c_ulong,
                timeout: std::ffi::c_int,
            ) -> std::ffi::c_int;
        }
        let mut pfds = [
            PollFd {
                fd: fd.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            },
            PollFd {
                fd: crate::interrupt::wake_read_fd().unwrap_or(-1),
                events: POLLIN,
                revents: 0,
            },
        ];
        let nfds = if pfds[1].fd >= 0 { 2 } else { 1 };
        let bounded = if self.wake_registered && nfds == 2 {
            duration
        } else {
            duration.min(Duration::from_millis(50))
        };
        let ms = bounded.as_millis().clamp(1, std::ffi::c_int::MAX as u128) as std::ffi::c_int;
        // SAFETY: `pfds` is a valid `pollfd` array of length `nfds`.
        let rc = unsafe { poll(pfds.as_mut_ptr(), nfds, ms) };
        if rc > 0 && pfds[0].revents != 0 {
            self.exited = true;
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn wait(&mut self, duration: Duration) {
        sleep_interruptible(duration);
    }
}

fn sleep_interruptible(duration: Duration) {
    const SLICE: Duration = Duration::from_millis(50);
    let started = Instant::now();
    while started.elapsed() < duration && !crate::interrupt::is_interrupted() {
        let left = duration.saturating_sub(started.elapsed());
        std::thread::sleep(left.min(SLICE));
    }
}

/// Stops an owned child process group on SIGINT: sends SIGTERM, waits up to `grace`
/// (aborting early on a second SIGINT), escalates to SIGKILL if still alive, and reaps
/// the child before returning.
pub(super) fn stop_for_interrupt(
    child: &mut std::process::Child,
    group: u32,
    nextest: bool,
    grace: Duration,
) {
    let effective_grace = if crate::interrupt::force_kill_requested() {
        Duration::ZERO
    } else {
        grace
    };
    if nextest {
        stop_nextest(child, effective_grace);
        return;
    }
    // Snapshot owned process groups while the leader is still un-reaped (so `group`
    // cannot be recycled by the OS). Include any process still in `group` even if the
    // leader already exited and reparented it to PID 1.
    #[cfg(unix)]
    let mut owned = owned_test_processes(group);
    #[cfg(unix)]
    for process in test_processes() {
        if process.group == group && !owned.iter().any(|existing| existing.pid == process.pid) {
            owned.push(process);
        }
    }
    if child.try_wait().ok().flatten().is_some() {
        #[cfg(unix)]
        for surviving in surviving_groups(&owned, &test_processes()) {
            kill_test_group(surviving);
        }
        return;
    }
    if !effective_grace.is_zero() {
        signal_test_group(group, 15);
        let began = Instant::now();
        while began.elapsed() < effective_grace {
            match child.try_wait() {
                Ok(Some(_)) => {
                    #[cfg(unix)]
                    for surviving in surviving_groups(&owned, &test_processes()) {
                        kill_test_group(surviving);
                    }
                    return;
                }
                Ok(None) => {
                    if crate::interrupt::force_kill_requested() {
                        break;
                    }
                    let left = effective_grace.saturating_sub(began.elapsed());
                    std::thread::sleep(Duration::from_millis(10).min(left));
                }
                Err(_) => break,
            }
        }
    }
    kill_test_group(group);
    #[cfg(unix)]
    for surviving in surviving_groups(&owned, &test_processes()) {
        kill_test_group(surviving);
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl FailureOutput {
    pub(super) fn new(file: fs::File) -> Self {
        Self {
            file,
            line: Vec::new(),
            discarded: false,
        }
    }

    pub(super) fn failed(&mut self) -> std::io::Result<bool> {
        self.read_chunk().map(|(failed, _)| failed)
    }

    // Poll one chunk at a time while the test runs. After exit, read up to the
    // observed end so even a descendant still writing cannot keep us here.
    fn drain_failed(&mut self) -> std::io::Result<bool> {
        use std::io::Seek as _;
        let mut remaining = self
            .file
            .metadata()?
            .len()
            .saturating_sub(self.file.stream_position()?);
        while remaining > 0 {
            let (failed, read) = self.read_chunk()?;
            if failed || read == 0 {
                return Ok(failed);
            }
            remaining = remaining.saturating_sub(read as u64);
        }
        Ok(false)
    }

    fn read_chunk(&mut self) -> std::io::Result<(bool, usize)> {
        use std::io::Read as _;
        const MAX_LINE: usize = 8 * 1024;
        let mut chunk = [0; MAX_LINE];
        let read = self.file.read(&mut chunk)?;
        for part in chunk[..read].split_inclusive(|byte| *byte == b'\n') {
            self.discarded |= self.line.len() + part.len() > MAX_LINE;
            if !self.discarded {
                self.line.extend_from_slice(part);
            }
            if part.ends_with(b"\n") {
                if !self.discarded
                    && is_failure_line(String::from_utf8_lossy(&self.line).trim_end())
                {
                    return Ok((true, read));
                }
                self.discarded = false;
                self.line.clear();
            }
        }
        Ok((false, read))
    }
}

pub(super) fn stop_nextest(child: &mut std::process::Child, grace: Duration) {
    let wait = |child: &mut std::process::Child, limit: Duration| {
        let started = Instant::now();
        loop {
            match child.try_wait() {
                // tmt:ignore a runner taken for running is signalled again and collected at the end all the same: what this spares is signals to a group that is gone
                Ok(Some(_)) => return true,
                // tmt:ignore how long a runner that does not end is waited for can only be told by the clock
                Ok(None)
                    if started.elapsed() < limit && !crate::interrupt::force_kill_requested() =>
                {
                    // tmt:ignore without the pause the loop only looks more often
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => return false,
            }
        }
    };
    let group = child.id();
    // Snapshot the owned groups before checking whether the parent has already exited.
    // A wrapper can exit before its independently grouped children are reparented and stopped.
    #[cfg(unix)]
    let mut owned = owned_test_processes(group);
    if wait(child, Duration::ZERO) {
        #[cfg(unix)]
        for surviving in surviving_groups(&owned, &test_processes()) {
            kill_test_group(surviving);
        }
        return;
    }
    signal_test_group(group, 15);
    let mut reaped = wait(child, grace);
    if !reaped && !crate::interrupt::force_kill_requested() {
        // The second signal asks nextest to force its units to stop.
        signal_test_group(group, 15);
        reaped = wait(child, grace.min(Duration::from_secs(1)));
    }
    #[cfg(unix)]
    {
        // tmt:ignore the second look only adds a test started between the two, which no test can place there
        if !reaped {
            // tmt:ignore as above
            owned.extend(owned_test_processes(group));
        }
        for surviving in surviving_groups(&owned, &test_processes()) {
            kill_test_group(surviving);
        }
    }
    if !reaped {
        // tmt:ignore the group of a runner that `ps` listed was stopped just above: this is for when `ps` could not be run
        kill_test_group(group);
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(unix)]
#[derive(Debug, PartialEq)]
pub(super) struct TestProcess {
    pub(super) pid: u32,
    pub(super) parent: u32,
    pub(super) group: u32,
    pub(super) started: String,
}

#[cfg(unix)]
pub(super) fn test_processes() -> Vec<TestProcess> {
    let Ok(processes) = Command::new("ps")
        .args([
            "-e", "-o", "pid=", "-o", "ppid=", "-o", "pgid=", "-o", "lstart=",
        ])
        .output()
    else {
        return vec![];
    };
    String::from_utf8_lossy(&processes.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some(TestProcess {
                pid: fields.next()?.parse().ok()?,
                parent: fields.next()?.parse().ok()?,
                group: fields.next()?.parse().ok()?,
                started: fields.collect::<Vec<_>>().join(" "),
            })
        })
        .collect()
}

/// The groups of the processes in `owned` that are still among `current`. A process is
/// the same one only with the same start and still in its group: its number alone may
/// by now be another's, and it may have moved to a group that was never the runner's.
#[cfg(unix)]
pub(super) fn surviving_groups(owned: &[TestProcess], current: &[TestProcess]) -> BTreeSet<u32> {
    current
        .iter()
        .filter(|process| {
            owned.iter().any(|before| {
                process.pid == before.pid
                    && process.group == before.group
                    && process.started == before.started
            })
        })
        .map(|process| process.group)
        .collect()
}

#[cfg(unix)]
pub(super) fn owned_test_processes(root: u32) -> Vec<TestProcess> {
    owned_among(test_processes(), root)
}

/// Of the processes in `data`, those `root` started, directly or through others, that
/// are in a group one of them leads.
#[cfg(unix)]
pub(super) fn owned_among(data: Vec<TestProcess>, root: u32) -> Vec<TestProcess> {
    let mut owned = HashSet::from([root]);
    loop {
        let before = owned.len();
        for process in &data {
            if owned.contains(&process.parent) {
                owned.insert(process.pid);
            }
        }
        if owned.len() == before {
            break;
        }
    }
    // Only signal groups that are independently owned, rather than a group a
    // child happened to join. Retain member identities in case its leader exits.
    let groups: HashSet<_> = data
        .iter()
        .filter(|process| process.pid == process.group && owned.contains(&process.pid))
        .map(|process| process.group)
        .collect();
    data.into_iter()
        .filter(|process| owned.contains(&process.pid) && groups.contains(&process.group))
        .collect()
}

/// Non-blocking check for whether `pid` has exited WITHOUT reaping it (`WNOWAIT`).
/// Keeping the child as an unreaped zombie guarantees its PID/PGID cannot be
/// recycled by the OS before we signal its process group.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn peek_child_exited(pid: u32) -> std::io::Result<bool> {
    const P_PID: std::ffi::c_uint = 1;
    const WNOHANG: std::ffi::c_int = 0x0000_0001;
    const WEXITED: std::ffi::c_int = 0x0000_0004;
    #[cfg(target_os = "macos")]
    const WNOWAIT: std::ffi::c_int = 0x0000_0020;
    #[cfg(target_os = "linux")]
    const WNOWAIT: std::ffi::c_int = 0x0100_0000;

    loop {
        match crate::leftovers::waitid_exited(P_PID, pid, WEXITED | WNOHANG | WNOWAIT) {
            Ok(exited) => return Ok(exited),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Checks whether `child` has exited; if so, cleans up its process group BEFORE
/// reaping (while the zombie still owns `group`, preventing PGID reuse races) and
/// then reaps and returns its `ExitStatus`.
pub(super) fn try_reap_child(
    child: &mut std::process::Child,
    group: u32,
    cleanup_group: bool,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        if cleanup_group {
            if !peek_child_exited(group)? {
                return Ok(None);
            }
            kill_test_group(group);
            return child.wait().map(Some);
        }
        child.try_wait()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        #[cfg(unix)]
        if cleanup_group {
            let mut owned = owned_test_processes(group);
            for process in test_processes() {
                if process.group == group
                    && !owned.iter().any(|existing| existing.pid == process.pid)
                {
                    owned.push(process);
                }
            }
            if let Some(status) = child.try_wait()? {
                for surviving in surviving_groups(&owned, &test_processes()) {
                    kill_test_group(surviving);
                }
                return Ok(Some(status));
            }
            return Ok(None);
        }
        let _ = (group, cleanup_group);
        child.try_wait()
    }
}

pub(super) fn kill_test_group(id: u32) {
    signal_test_group(id, 9);
}

pub(super) fn signal_test_group(id: u32, signal: i32) {
    // Never signal group 0 (this process's own group) or 1 (init).
    if id <= 1 {
        return;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        unsafe extern "C" {
            fn killpg(group: std::ffi::c_int, signal: std::ffi::c_int) -> std::ffi::c_int;
        }
        if let Ok(group) = std::ffi::c_int::try_from(id)
            && group > 1
        {
            // SAFETY: the argument is the child PID (> 1) used to create its own test group.
            unsafe { killpg(group, signal) };
        }
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    let _ = Command::new("kill")
        .args([format!("-{signal}"), "--".to_owned(), format!("-{id}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    #[cfg(not(unix))]
    let _ = (id, signal);
}

/// Has the kernel kill the command when this process dies, however it dies.
///
/// A signal that can be caught is answered by stopping and reaping every child
/// (`crate::interrupt`). SIGKILL and an out-of-memory kill run no handler: the children,
/// in process groups of their own, would run on with nobody to enforce their timeout,
/// holding the work directory's lock. On Linux `PR_SET_PDEATHSIG` closes that for the
/// direct child. It is not inherited through `fork`, so what the child started itself
/// (the tests under a wrapper or `cargo nextest`, `rustc` under `cargo`) is not covered,
/// and other systems have nothing like it.
///
/// The kernel sends the signal when the *thread* that started the child ends. Every
/// caller waits for its child on the thread that started it, so that thread is there
/// for as long as the child is.
#[cfg(target_os = "linux")]
pub(super) fn die_with_parent(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;

    unsafe extern "C" {
        fn prctl(option: std::ffi::c_int, ...) -> std::ffi::c_int;
        fn getppid() -> std::ffi::c_int;
    }
    const PR_SET_PDEATHSIG: std::ffi::c_int = 1;
    const SIGKILL: std::ffi::c_ulong = 9;
    /// `ESRCH`: the process (here the parent) does not exist.
    const ESRCH: i32 = 3;
    let parent = std::process::id();
    // SAFETY: `prctl` and `getppid` are plain system calls, safe between `fork` and
    // `exec`; the closure allocates nothing (an error made from a raw `errno` holds no
    // allocation). glibc reads four `unsigned long` arguments after the option, so all
    // four are passed.
    unsafe {
        command.pre_exec(move || {
            let unused: std::ffi::c_ulong = 0;
            if prctl(PR_SET_PDEATHSIG, SIGKILL, unused, unused, unused) == -1 {
                // Not being able to ask is no reason not to run the command.
                return Ok(());
            }
            // The parent may have died before the request was made: then nothing will
            // ever be sent, and the command must not start.
            if u32::try_from(getppid()).ok() != Some(parent) {
                return Err(std::io::Error::from_raw_os_error(ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn die_with_parent(_: &mut Command) {}

pub(super) const DEFAULT_BASELINE_TIMEOUT: Duration = Duration::from_secs(3600);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum BaselineRun {
    Passed,
    TimedOut {
        elapsed: Duration,
        log: Option<PathBuf>,
        log_summary: Vec<String>,
    },
    Failed {
        reason: &'static str,
        elapsed: Duration,
        log: PathBuf,
        log_summary: Vec<String>,
    },
}

fn truncate_utf8_line(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_string();
    }
    const ELLIPSIS: &str = "...";
    let budget = max_bytes.saturating_sub(ELLIPSIS.len());
    let mut end = 0usize;
    for (idx, ch) in line.char_indices() {
        let next = idx + ch.len_utf8();
        if next > budget {
            break;
        }
        end = next;
    }
    let mut out = String::with_capacity(end + ELLIPSIS.len());
    out.push_str(&line[..end]);
    out.push_str(ELLIPSIS);
    out
}

/// Extracts high-signal failure/panic lines from a baseline test log (libtest, nextest,
/// or generic test output), bounded by line count, per-line byte limit, and total byte budget.
pub fn summarize_baseline_log(text: &str) -> Vec<String> {
    const MAX_LINES: usize = 20;
    const MAX_FALLBACK_LINES: usize = 10;
    const MAX_LINE_BYTES: usize = 256;
    const MAX_BYTES: usize = 2048;

    let lines: Vec<&str> = text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();

    let mut picked: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    let push_line = |picked: &mut Vec<String>, bytes: &mut usize, line: &str| -> bool {
        let sanitized = crate::report::sanitize_inline(line.trim_end());
        if sanitized.is_empty() {
            return true;
        }
        let clipped = truncate_utf8_line(&sanitized, MAX_LINE_BYTES);
        if picked.len() >= MAX_LINES {
            return false;
        }
        let next_bytes = *bytes + clipped.len() + 1;
        if next_bytes > MAX_BYTES {
            return false;
        }
        *bytes = next_bytes;
        picked.push(clipped);
        true
    };

    let mut include_next_panic_detail = false;
    for line in &lines {
        let trimmed = line.trim();
        if include_next_panic_detail {
            include_next_panic_detail = false;
            if !trimmed.is_empty() && !trimmed.starts_with("note:") {
                if !push_line(&mut picked, &mut bytes, line) {
                    break;
                }
                continue;
            }
        }
        let is_panic = trimmed.starts_with("thread '") && trimmed.contains("panicked at");
        let is_signal = is_failure_line(trimmed)
            || trimmed.starts_with("FAIL [")
            || is_panic
            || trimmed.starts_with("test result: FAILED")
            || trimmed.starts_with("error:")
            || trimmed.starts_with("fatal:")
            || trimmed.starts_with("Error:")
            || trimmed.starts_with("FATAL:");
        if is_signal {
            if !push_line(&mut picked, &mut bytes, line) {
                break;
            }
            if is_panic {
                include_next_panic_detail = true;
            }
        }
    }

    if !picked.is_empty() {
        return picked;
    }

    // Fallback when no structured failure/panic line matched: last non-empty lines.
    let non_empty: Vec<&str> = lines
        .into_iter()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let start = non_empty.len().saturating_sub(MAX_FALLBACK_LINES);
    for line in &non_empty[start..] {
        if !push_line(&mut picked, &mut bytes, line) {
            break;
        }
    }
    picked
}

fn read_log_tail_summary(log: &mut fs::File) -> Result<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL_LIMIT: u64 = 64 * 1024;
    let len = log.metadata()?.len();
    log.seek(SeekFrom::Start(len.saturating_sub(TAIL_LIMIT)))?;
    let mut tail = Vec::new();
    log.take(TAIL_LIMIT).read_to_end(&mut tail)?;
    let text = String::from_utf8_lossy(&tail);
    Ok(summarize_baseline_log(&text))
}

/// Unparking the reader avoids waiting for the next polling interval. A final
/// snapshot includes everything written before the exit notification.
fn watch_baseline(
    path: &Path,
    started: Instant,
    done: &std::sync::atomic::AtomicBool,
) -> Vec<(String, Duration)> {
    use std::io::Read;
    use std::sync::atomic::Ordering;
    let finished = || {
        if !done.load(Ordering::Acquire) {
            std::thread::park_timeout(Duration::from_millis(10));
        }
        done.load(Ordering::Acquire)
    };
    if finished() {
        // Short runs need just one read of the completed log.
        return effects::watch_tests(path, started, done);
    }
    let mut ends = Vec::new();
    let Ok(mut file) = fs::File::open(path) else {
        return ends;
    };
    let mut read = 0;
    let mut line = Vec::new();
    let mut last = false;
    loop {
        let Ok(meta) = file.metadata() else {
            return ends;
        };
        let now = started.elapsed();
        let mut snapshot = (&mut file).take(meta.len().saturating_sub(read));
        let mut chunk = [0; 16384];
        while let Ok(n) = snapshot.read(&mut chunk) {
            if n == 0 {
                break;
            }
            read += n as u64;
            for &byte in &chunk[..n] {
                if byte == b'\n' {
                    if let Ok(text) = std::str::from_utf8(&line)
                        && let Some((name, outcome)) = text
                            .strip_prefix("test ")
                            .and_then(|s| s.split_once(" ... "))
                        && ["ok", "ignored", "FAILED"]
                            .iter()
                            .any(|s| outcome.starts_with(s))
                    {
                        let name = name.split_once(" - ").map_or(name, |(name, _)| name);
                        ends.push((name.to_owned(), now));
                    }
                    line.clear();
                } else if line.len() < 4096 {
                    line.push(byte);
                }
            }
        }
        if last {
            return ends;
        }
        last = finished();
    }
}

/// Keeps diagnostics on disk so a descendant holding stdout open cannot hold up the driver.
pub(super) fn run_baseline(
    bin: &TestBinary,
    env: &[(&str, &str)],
    timeout: Duration,
    path: &Path,
    timing_only: bool,
) -> Result<BaselineRun> {
    let mut suffix = 0;
    let (path, mut log) = loop {
        let candidate = if suffix == 0 {
            path.to_path_buf()
        } else {
            path.with_extension(format!("{suffix}.log"))
        };
        match fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&candidate)
        {
            Ok(log) => break (candidate, log),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => suffix += 1,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("creating baseline log {}", candidate.display()));
            }
        }
    };
    let started = Instant::now();
    let run = || run_binary(bin, None, env, timeout, RunOutput::Capture(&log), 1);
    let recording = env.iter().any(|(name, _)| *name == "TMT_TRACE");
    let result = if recording && matches!(bin.runner, Runner::Exe(_)) {
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let watch = scope.spawn(|| watch_baseline(&path, started, &done));
            let result = {
                let _done = effects::DoneOnDrop(&done);
                run()
            };
            watch.thread().unpark();
            // Without the times the tests are recorded in no particular order.
            let ends = watch.join().unwrap_or_default();
            let _ = (bin.test_times).set(effects::times_from_ends(&ends, bin.libtest_threads(1)));
            result
        })
    } else {
        run()
    }
    .with_context(|| {
        format!(
            "running baseline for `{}`; output: {}",
            bin.name,
            path.display()
        )
    })?;
    let elapsed = started.elapsed();
    if result == Outcome::Pass {
        drop(log);
        fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        return Ok(BaselineRun::Passed);
    }
    if result == Outcome::Timeout {
        if timing_only {
            drop(log);
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            return Ok(BaselineRun::TimedOut {
                elapsed,
                log: None,
                log_summary: Vec::new(),
            });
        }
        let log_summary = read_log_tail_summary(&mut log).unwrap_or_default();
        return Ok(BaselineRun::TimedOut {
            elapsed,
            log: Some(path),
            log_summary,
        });
    }
    let reason = match result {
        Outcome::Pass | Outcome::Timeout => unreachable!("handled above"),
        Outcome::Fail => "do not pass on the unmutated code",
        Outcome::Unable | Outcome::ExternalKill => "could not be evaluated on the unmutated code",
    };
    let log_summary = read_log_tail_summary(&mut log)?;
    Ok(BaselineRun::Failed {
        reason,
        elapsed,
        log: path,
        log_summary,
    })
}

pub(super) fn run_source_tests(binaries: &[&TestBinary], sharing: usize) -> Result<Outcome> {
    for bin in binaries {
        bin.warn_timeout_conflict(None);
        let outcome = run_binary(
            bin,
            None,
            &[],
            bin.mutant_limit(bin.baseline),
            RunOutput::FirstFailure,
            sharing,
        )?;
        if outcome != Outcome::Pass {
            return Ok(outcome);
        }
    }
    Ok(Outcome::Pass)
}

/// A line of libtest output that reports a failed test.
pub(super) fn is_failure_line(line: &str) -> bool {
    line.starts_with("test ") && line.ends_with(" ... FAILED")
}

/// Calls `work(i)` once for every `i < count`, on up to `workers` threads, and returns the
/// results in index order. The first error wins.
pub(super) fn run_pool<T: Send>(
    count: usize,
    workers: usize,
    work: impl Fn(usize) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    let partial = run_pool_partial(count, workers, work)?;
    if crate::interrupt::is_interrupted() {
        return Err(crate::interrupt::Interrupted.into());
    }
    Ok(partial.into_iter().flatten().collect())
}

/// Calls `work(i)` for the `i < count` on up to `workers` threads until `stop` is set,
/// and returns what each call came to (formal/tla/JobPool.tla). A job that fails, by an
/// error or by a panic, sets `stop`: from then on no worker begins another job, and a
/// panic comes back as the error of its job instead of only after every other job ran.
/// The results come in no particular order.
pub(super) fn pool_until<T: Send>(
    count: usize,
    workers: usize,
    stop: &std::sync::atomic::AtomicBool,
    work: impl Fn(usize) -> Result<T> + Sync,
) -> Vec<(usize, Result<T>)> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    if count == 0 {
        return vec![];
    }
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers.clamp(1, count))
            .map(|_| {
                scope.spawn(|| {
                    let mut mine = vec![];
                    while !stop.load(Ordering::Acquire) && !crate::interrupt::is_interrupted() {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= count {
                            break;
                        }
                        let result =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(index)))
                                .unwrap_or_else(|payload| Err(panicked(payload.as_ref())));
                        if result.is_err() {
                            stop.store(true, Ordering::Release);
                        }
                        mine.push((index, result));
                    }
                    mine
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
            })
            .collect()
    })
}

/// The error that a panic of a job comes to, with its message when it has one.
fn panicked(payload: &(dyn std::any::Any + Send)) -> anyhow::Error {
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
    match message {
        Some(message) => anyhow::anyhow!("a worker panicked: {message}"),
        None => anyhow::anyhow!("a worker panicked"),
    }
}

/// Calls `work(i)` on up to `workers` threads, returning completed items in index order.
/// When interrupted by `SIGINT` / `SIGTERM`, stops scheduling new items and returns `Ok`
/// with `Some(T)` for completed items and `None` for interrupted or unstarted items.
/// Non-interrupt errors still fail the pool (first error in index order wins).
pub(super) fn run_pool_partial<T: Send>(
    count: usize,
    workers: usize,
    work: impl Fn(usize) -> Result<T> + Sync,
) -> Result<Vec<Option<T>>> {
    if count == 0 {
        return Ok(vec![]);
    }
    let stop = std::sync::atomic::AtomicBool::new(false);
    let done = pool_until(count, workers, &stop, work);
    let mut ordered: Vec<Option<Result<T>>> = (0..count).map(|_| None).collect();
    for (index, result) in done {
        ordered[index] = Some(result);
    }
    let mut out = Vec::with_capacity(count);
    for slot in ordered {
        match slot {
            Some(Ok(value)) => out.push(Some(value)),
            Some(Err(err)) if crate::interrupt::is_interrupted_err(&err) => out.push(None),
            Some(Err(err)) => return Err(err),
            None => out.push(None),
        }
    }
    Ok(out)
}

pub(super) fn nextest_flags(
    packages: &[CargoPackageSpec],
    copy: &Path,
    flags: &[String],
) -> Vec<String> {
    let mut args = package_flags(packages, copy);
    args.extend_from_slice(flags);
    args
}
