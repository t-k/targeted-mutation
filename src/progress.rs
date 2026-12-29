use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const UPDATE_INTERVAL: Duration = Duration::from_secs(5);

/// Formats a measured baseline duration compactly (`0.0s`, `2.5s`, `12s`, `1m30s`, `1h5m`).
pub(crate) fn format_measured_duration(duration: Duration) -> String {
    let secs = duration.as_secs_f64();
    if secs < 9.95 {
        return format!("{secs:.1}s");
    }
    let rounded = secs.round() as u64;
    if rounded < 60 {
        format!("{rounded}s")
    } else if rounded < 3600 {
        format!("{}m{}s", rounded / 60, rounded % 60)
    } else {
        format!("{}h{}m", rounded / 3600, (rounded % 3600) / 60)
    }
}

/// Formats an approximate ETA duration (`0s`, `<1s`, `12s`, `1m30s`, `1h5m`).
pub(crate) fn format_approx_duration(duration: Duration) -> String {
    if duration.is_zero() {
        return "0s".to_string();
    }
    let rounded = duration.as_secs_f64().round() as u64;
    if rounded == 0 {
        "<1s".to_string()
    } else if rounded < 60 {
        format!("{rounded}s")
    } else if rounded < 3600 {
        format!("{}m{}s", rounded / 60, rounded % 60)
    } else {
        format!("{}h{}m", rounded / 3600, (rounded % 3600) / 60)
    }
}

fn div_duration_usize(duration: Duration, divisor: usize) -> Duration {
    let divisor = divisor.max(1);
    if let Ok(d) = u32::try_from(divisor) {
        return duration / d;
    }
    let total_nanos =
        u128::from(duration.as_secs()) * 1_000_000_000 + u128::from(duration.subsec_nanos());
    let q = total_nanos / (divisor as u128);
    Duration::new((q / 1_000_000_000) as u64, (q % 1_000_000_000) as u32)
}

/// What starting a test program costs, whatever few tests it is to run.
const PROGRAM_START: Duration = Duration::from_millis(5);

/// How long serial work takes, at least and at most.
///
/// A mutant that is found out stops at the first test that fails, in most cases in the
/// quickest test program. One that survives runs all the tests that reach it. Which it
/// will be is not known in advance, so neither end alone is a useful estimate. Mutants
/// that run into their time limit are in neither.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Work {
    pub(crate) least: Duration,
    pub(crate) most: Duration,
}

impl Work {
    // The formatter divides both bounds by jobs. Allow half the ideal
    // incremental speedup for shared Cargo capacity and worker setup.
    pub(crate) fn source_parallelism(mut self, workers: usize) -> Self {
        if workers > 1 {
            let extra = (workers - 1) as f64 / (workers as f64 + 1.0);
            self.most = self.most.saturating_add(
                Duration::try_from_secs_f64(self.most.as_secs_f64() * extra)
                    .unwrap_or(Duration::MAX),
            );
        }
        self
    }

    /// `count` mutants that are built one by one, each run by the test programs (the time of
    /// each) until one finds it out.
    pub(crate) fn of_builds(count: usize, build: Duration, tests: &[Duration]) -> Self {
        let quickest = tests.iter().min().copied().unwrap_or_default();
        let all = (tests.iter()).fold(Duration::ZERO, |sum, test| sum.saturating_add(*test));
        let of_all = |one: Duration| {
            build
                .saturating_add(one)
                .saturating_mul(u32::try_from(count).unwrap_or(u32::MAX))
        };
        Self {
            least: of_all(quickest),
            most: of_all(all),
        }
    }

    /// Work that takes the same time however the mutants come out.
    #[cfg(test)]
    pub(crate) fn exactly(time: Duration) -> Self {
        Self {
            least: time,
            most: time,
        }
    }

    /// The runs of one mutant: for each test program the time of its baseline, how many of
    /// its tests are run and how many it has.
    pub(crate) fn of_runs(runs: impl Iterator<Item = (Duration, usize, usize)>) -> Self {
        let mut quickest: Option<(Duration, Duration)> = None;
        let mut most = Duration::ZERO;
        for (baseline, selected, tests) in runs {
            // The tests are not timed one by one. The slow one may be among the selected,
            // so only the least time is by their share.
            let share = if selected < tests {
                baseline
                    .mul_f64(selected as f64 / tests as f64)
                    .max(PROGRAM_START.min(baseline))
            } else {
                baseline
            };
            most = most.saturating_add(baseline);
            // The programs are run by the time of their baselines, the quickest first.
            if quickest.is_none_or(|(first, _)| baseline < first) {
                quickest = Some((baseline, share));
            }
        }
        Self {
            least: quickest.map_or(Duration::ZERO, |(_, share)| share),
            most,
        }
    }

    pub(crate) fn saturating_add(self, other: Self) -> Self {
        Self {
            least: self.least.saturating_add(other.least),
            most: self.most.saturating_add(other.most),
        }
    }
}

/// Formats the initial evaluation estimate emitted before running a batch of mutants.
///
/// `total_work` is the estimated aggregate serial work across all `total` mutants
/// (for probe evaluation, the sum of the [`Work`] of each job; for source rebuilds,
/// [`Work::of_builds`]). It is shown as a range where its two ends
/// are not written alike.
/// Returns `None` when progress reporting is disabled or `total == 0`.
pub(crate) fn format_initial_estimate(
    enabled: bool,
    label: &str,
    total: usize,
    jobs: usize,
    baseline_build: Duration,
    baseline_test: Duration,
    total_work: Work,
) -> Option<String> {
    if !enabled || total == 0 {
        return None;
    }
    let effective_jobs = jobs.max(1).min(total);
    let [least, most] = [total_work.least, total_work.most]
        .map(|work| format_approx_duration(div_duration_usize(work, effective_jobs)));
    let est = if least == most {
        least
    } else {
        format!("{least} to {most}")
    };
    Some(format!(
        "evaluating {total} {label} (jobs={effective_jobs}, baseline build={}, test={}, est. ~{est}, excluding timeouts)...",
        format_measured_duration(baseline_build),
        format_measured_duration(baseline_test),
    ))
}

fn format_eta(completed: usize, cached: usize, total: usize, elapsed: Duration) -> String {
    let executed = completed.saturating_sub(cached);
    if executed == 0 || completed >= total {
        return String::new();
    }
    let elapsed_secs = elapsed.as_secs_f64();
    if elapsed_secs < 0.01 {
        return String::new();
    }
    let remaining = (total - completed) as f64 * (elapsed_secs / executed as f64);
    format_remaining(remaining)
}

fn format_remaining(remaining: f64) -> String {
    let secs = remaining.round() as u64;
    if secs < 60 {
        format!(", ~{secs}s remaining")
    } else if secs < 3600 {
        format!(", ~{}m{}s remaining", secs / 60, secs % 60)
    } else {
        format!(", ~{}h{}m remaining", secs / 3600, (secs % 3600) / 60)
    }
}

pub(crate) enum Outcome {
    Failed,
    TimedOut,
    Survived,
    Unable,
    Unviable,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    failed: usize,
    timed_out: usize,
    survived: usize,
    unable: usize,
    unviable: usize,
    cached: usize,
}

impl Counts {
    fn completed(self) -> usize {
        self.failed + self.timed_out + self.survived + self.unable + self.unviable
    }
}

#[derive(Default)]
struct CompletionRate {
    last_elapsed: Duration,
    last_executed: usize,
    per_second: f64,
}

impl CompletionRate {
    fn eta(&mut self, counts: Counts, total: usize, workers: usize, elapsed: Duration) -> String {
        let completed = counts.completed();
        if workers <= 1 {
            return format_eta(completed, counts.cached, total, elapsed);
        }
        let executed = completed.saturating_sub(counts.cached);
        if executed < workers || completed >= total || elapsed < Duration::from_millis(10) {
            return String::new();
        }
        // Wall-clock throughput already includes parallelism. Wait for one
        // wave of real completions, then smooth the deltas between reports.
        let interval = elapsed.saturating_sub(self.last_elapsed).as_secs_f64();
        if interval >= 0.01 {
            let sample = (executed - self.last_executed) as f64 / interval;
            self.per_second = if self.last_executed == 0 {
                sample
            } else {
                // Limit bursts and avoid exponential ETA growth during a long stall.
                let average = executed as f64 / elapsed.as_secs_f64();
                (0.75 * self.per_second + 0.25 * sample)
                    .min(2.0 * self.per_second)
                    .max(average / 2.0)
            };
            self.last_elapsed = elapsed;
            self.last_executed = executed;
        }
        format_remaining((total - completed) as f64 / self.per_second)
    }
}

pub(crate) struct Progress(Option<Mutex<Counts>>);

impl Progress {
    pub(crate) fn complete(&self, outcome: Outcome) {
        self.record(outcome, false);
    }

    pub(crate) fn complete_cached(&self, outcome: Outcome) {
        self.record(outcome, true);
    }

    fn record(&self, outcome: Outcome, cached: bool) {
        if let Some(counts) = &self.0 {
            let mut counts = counts.lock().unwrap();
            let counter = match outcome {
                Outcome::Failed => &mut counts.failed,
                Outcome::TimedOut => &mut counts.timed_out,
                Outcome::Survived => &mut counts.survived,
                Outcome::Unable => &mut counts.unable,
                Outcome::Unviable => &mut counts.unviable,
            };
            *counter += 1;
            if cached {
                counts.cached += 1;
            }
        }
    }
}

pub(crate) fn track<T>(
    enabled: bool,
    label: &str,
    total: usize,
    run: impl FnOnce(&Progress) -> T,
) -> T {
    track_workers(enabled, label, total, 1, run)
}

pub(crate) fn track_workers<T>(
    enabled: bool,
    label: &str,
    total: usize,
    workers: usize,
    run: impl FnOnce(&Progress) -> T,
) -> T {
    let started = Instant::now();
    let mut rate = CompletionRate::default();
    track_with_reporter(enabled, total, UPDATE_INTERVAL, run, |counts| {
        let eta = rate.eta(counts, total, workers, started.elapsed());
        eprintln!("{}", mutant_line(label, counts, total, &eta));
    })
}

fn mutant_line(label: &str, counts: Counts, total: usize, eta: &str) -> String {
    let completed = counts.completed();
    let unviable = if counts.unviable == 0 {
        String::new()
    } else {
        format!(", {} unviable", counts.unviable)
    };
    format!(
        "tmt: {label}: {completed}/{total} completed ({} failed, {} timed out, {} survived, {} unevaluated{unviable}{eta})",
        counts.failed, counts.timed_out, counts.survived, counts.unable,
    )
}

pub(crate) fn track_baselines<T>(
    enabled: bool,
    total: usize,
    run: impl FnOnce(&Progress) -> T,
) -> T {
    let started = Instant::now();
    track_with_reporter(enabled, total, UPDATE_INTERVAL, run, |counts| {
        let eta = format_eta(counts.completed(), counts.cached, total, started.elapsed());
        eprintln!(
            "tmt: baselines: {}/{total} completed ({} failed{eta})",
            counts.completed(),
            counts.failed
        );
    })
}

/// Progress of following the surviving mutants through the tests. `Unable` stands for a
/// mutant whose recorded run could not be compared.
pub(crate) fn track_effects<T>(enabled: bool, total: usize, run: impl FnOnce(&Progress) -> T) -> T {
    let started = Instant::now();
    track_with_reporter(enabled, total, UPDATE_INTERVAL, run, |counts| {
        let eta = format_eta(counts.completed(), counts.cached, total, started.elapsed());
        eprintln!("{}", effects_line(counts, total, &eta));
    })
}

fn effects_line(counts: Counts, total: usize, eta: &str) -> String {
    format!(
        "tmt: tracing survivors: {}/{total} completed ({} without a usable trace{eta})",
        counts.completed(),
        counts.unable,
    )
}

pub(crate) fn track_timeout_rechecks<T>(
    enabled: bool,
    label: &str,
    total: usize,
    run: impl FnOnce(&Progress) -> T,
) -> T {
    let started = Instant::now();
    track_with_reporter(enabled, total, UPDATE_INTERVAL, run, |counts| {
        let eta = format_eta(counts.completed(), counts.cached, total, started.elapsed());
        eprintln!(
            "tmt: {label}: {}/{} completed ({} pending, {} confirmed, {} recovered, {} unevaluated{eta})",
            counts.completed(),
            total,
            total - counts.completed(),
            counts.timed_out,
            counts.survived,
            counts.unable
        );
    })
}

fn track_with_reporter<T>(
    enabled: bool,
    total: usize,
    interval: Duration,
    run: impl FnOnce(&Progress) -> T,
    mut emit: impl FnMut(Counts) + Send,
) -> T {
    if !enabled || total == 0 {
        return run(&Progress(None));
    }

    let progress = Progress(Some(Mutex::default()));
    let counts = progress.0.as_ref().unwrap();
    thread::scope(|scope| {
        let (_active, finished) = mpsc::channel::<()>();
        scope.spawn(move || {
            let mut report = || {
                let snapshot = *counts.lock().unwrap();
                emit(snapshot);
            };
            while finished.recv_timeout(interval) == Err(mpsc::RecvTimeoutError::Timeout) {
                report();
            }
            report();
        });
        // The sender drops before the scope joins the reporter, including on unwind.
        run(&progress)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic;
    use std::time::Duration;

    #[test]
    fn source_progress_separates_refusals_and_waits_for_live_workers() {
        let progress = Progress(Some(Mutex::default()));
        progress.complete_cached(Outcome::Unviable);
        progress.complete(Outcome::Unable);
        let line = || {
            let counts = *progress.0.as_ref().unwrap().lock().unwrap();
            let eta = CompletionRate::default().eta(counts, 5, 2, Duration::from_secs(4));
            mutant_line("source mutants", counts, 5, &eta)
        };
        assert!(line().contains("2/5 completed"));
        assert!(line().contains("1 unevaluated, 1 unviable"));
        assert!(!line().contains("remaining"));
        progress.complete(Outcome::Failed);
        assert!(line().contains("~4s remaining"));
    }

    #[test]
    fn parallel_eta_smooths_bursts_and_ignores_replays() {
        let mut rate = CompletionRate::default();
        let mut estimate = |live, cached, seconds| {
            let counts = Counts {
                failed: live,
                cached,
                survived: cached,
                ..Counts::default()
            };
            rate.eta(counts, 100, 4, Duration::from_secs(seconds))
        };
        assert_eq!(estimate(0, 50, 5), "");
        assert_eq!(estimate(3, 50, 8), "");
        assert_eq!(estimate(4, 50, 10), ", ~1m55s remaining");
        // The next interval contains only replays. Throughput decays by 25%.
        assert_eq!(estimate(4, 60, 15), ", ~2m0s remaining");
        // A burst cannot more than double the previous rate in one update.
        assert_eq!(estimate(24, 60, 20), ", ~27s remaining");
        assert_eq!(estimate(40, 60, 25), "");
    }

    #[test]
    fn source_estimate_discounts_parallel_build_speedup() {
        let work = Work::exactly(Duration::from_secs(30));
        assert_eq!(work.source_parallelism(1), work);
        let adjusted = work.source_parallelism(2);
        assert_eq!(adjusted.least, work.least);
        assert_eq!(adjusted.most / 2, Duration::from_secs(20));
    }

    #[test]
    fn heartbeat_reports_no_completions_while_work_is_running() {
        let (emit, seen) = std::sync::mpsc::channel();
        let result = track_with_reporter(
            true,
            1,
            Duration::from_millis(5),
            |progress| {
                assert_eq!(
                    seen.recv_timeout(Duration::from_secs(2)).unwrap(),
                    Counts::default()
                );
                progress.complete(Outcome::Survived);
                42
            },
            |counts| emit.send(counts).unwrap(),
        );
        assert_eq!(result, 42);
        assert_eq!(seen.try_iter().last().unwrap().survived, 1);
    }

    #[test]
    fn final_counts_only_include_completed_outcomes() {
        let (emit, seen) = std::sync::mpsc::channel();
        let result = track_with_reporter(
            true,
            5,
            Duration::from_secs(60),
            |progress| {
                for outcome in [
                    Outcome::Failed,
                    Outcome::TimedOut,
                    Outcome::Survived,
                    Outcome::Unable,
                ] {
                    progress.complete(outcome);
                }
                Err::<(), _>("campaign error")
            },
            |counts| emit.send(counts).unwrap(),
        );
        assert_eq!(result, Err("campaign error"));
        let counts = seen.try_recv().unwrap();
        assert_eq!(
            (
                counts.failed,
                counts.timed_out,
                counts.survived,
                counts.unable
            ),
            (1, 1, 1, 1)
        );
        assert_eq!(counts.completed(), 4);
        assert!(seen.try_recv().is_err());
    }

    #[test]
    fn quiet_and_empty_campaigns_do_not_report() {
        for (enabled, total) in [(false, 1), (true, 0)] {
            track_with_reporter(
                enabled,
                total,
                Duration::ZERO,
                |progress| progress.complete(Outcome::Survived),
                |_| panic!("an inactive campaign must not report"),
            );
        }
        assert_eq!(track(false, "mutation test", 1, |_| 42), 42);
    }

    #[test]
    fn reporting_stops_when_the_campaign_panics() {
        let (emit, seen) = std::sync::mpsc::channel();
        let result = panic::catch_unwind(|| {
            track_with_reporter(
                true,
                1,
                Duration::from_secs(60),
                |progress| {
                    progress.complete(Outcome::Failed);
                    panic!("campaign panic");
                },
                |counts| emit.send(counts).unwrap(),
            );
        });
        assert!(result.is_err());
        assert_eq!(seen.try_iter().last().unwrap().failed, 1);
    }

    #[test]
    fn format_eta_handles_boundaries_and_units() {
        assert_eq!(format_eta(0, 0, 10, Duration::from_secs(5)), "");
        assert_eq!(format_eta(10, 0, 10, Duration::from_secs(5)), "");
        assert_eq!(format_eta(1, 0, 10, Duration::from_millis(1)), "");
        // Cached checkpoint replays must not fabricate a near-zero ETA before any real run completes.
        assert_eq!(format_eta(8, 8, 10, Duration::from_secs(1)), "");
        // 8 cached + 1 executed in 5s => 1 remaining takes ~5s (not 1 * 5/9 ~= 1s).
        assert_eq!(
            format_eta(9, 8, 10, Duration::from_secs(5)),
            ", ~5s remaining"
        );
        assert_eq!(
            format_eta(2, 0, 10, Duration::from_secs(4)),
            ", ~16s remaining"
        );
        assert_eq!(
            format_eta(1, 0, 10, Duration::from_secs(10)),
            ", ~1m30s remaining"
        );
        assert_eq!(
            format_eta(1, 0, 100, Duration::from_secs(60)),
            ", ~1h39m remaining"
        );
    }

    #[test]
    fn duration_formatters_handle_rounding_boundaries() {
        assert_eq!(format_measured_duration(Duration::ZERO), "0.0s");
        assert_eq!(format_measured_duration(Duration::from_millis(350)), "0.3s");
        assert_eq!(
            format_measured_duration(Duration::from_millis(9_940)),
            "9.9s"
        );
        assert_eq!(
            format_measured_duration(Duration::from_millis(9_950)),
            "10s"
        );
        assert_eq!(
            format_measured_duration(Duration::from_millis(59_499)),
            "59s"
        );
        assert_eq!(
            format_measured_duration(Duration::from_millis(59_500)),
            "1m0s"
        );
        assert_eq!(
            format_measured_duration(Duration::from_millis(3_599_499)),
            "59m59s"
        );
        assert_eq!(
            format_measured_duration(Duration::from_millis(3_599_500)),
            "1h0m"
        );
        assert_eq!(format_measured_duration(Duration::from_secs(3925)), "1h5m");

        assert_eq!(format_approx_duration(Duration::ZERO), "0s");
        assert_eq!(format_approx_duration(Duration::from_millis(1)), "<1s");
        assert_eq!(format_approx_duration(Duration::from_millis(499)), "<1s");
        assert_eq!(format_approx_duration(Duration::from_millis(500)), "1s");
        assert_eq!(format_approx_duration(Duration::from_millis(59_499)), "59s");
        assert_eq!(
            format_approx_duration(Duration::from_millis(59_500)),
            "1m0s"
        );
        assert_eq!(
            format_approx_duration(Duration::from_millis(3_599_499)),
            "59m59s"
        );
        assert_eq!(
            format_approx_duration(Duration::from_millis(3_599_500)),
            "1h0m"
        );
        assert_eq!(format_approx_duration(Duration::from_secs(3925)), "1h5m");
    }

    #[test]
    fn work_is_between_one_early_failure_and_every_test() {
        let ms = Duration::from_millis;
        let work = |runs: &[(u64, usize, usize)]| {
            Work::of_runs(runs.iter().map(|&(time, some, all)| (ms(time), some, all)))
        };
        let between = |least, most| Work {
            least: ms(least),
            most: ms(most),
        };
        assert_eq!(work(&[]), Work::default());
        // All the tests of one program: it cannot be told how early one fails.
        assert_eq!(work(&[(800, 10, 10)]), between(800, 800));
        // Some of them take their share, but the slow one can be among them.
        assert_eq!(work(&[(800, 1, 10)]), between(80, 800));
        // The program has to start, whatever few tests it runs.
        assert_eq!(work(&[(800, 1, 1000)]), between(5, 800));
        assert_eq!(work(&[(2, 1, 1000)]), between(2, 2));
        // The quickest program first, which finds most mutants out. With one program for
        // each test (`walkdir`), the sum was 38 times what the run took.
        assert_eq!(
            work(&[(300, 1, 1), (100, 1, 1), (600, 2, 4)]),
            between(100, 1000)
        );
        assert_eq!(work(&[(100, 1, 1); 200]), between(100, 20_000));
        // A program without a list of its tests (a harness of its own, doctests).
        assert_eq!(work(&[(50, 0, 0)]), between(50, 50));
        let sum = work(&[(800, 1, 10)]).saturating_add(Work::exactly(ms(20)));
        assert_eq!(sum, between(100, 820));
        assert_eq!(
            Work::exactly(Duration::MAX).saturating_add(sum).most,
            Duration::MAX
        );
    }

    #[test]
    fn mutants_built_one_by_one_are_found_out_by_the_first_program_or_by_none() {
        let secs = Duration::from_secs;
        let work = |count, build, tests: &[u64]| {
            let tests: Vec<Duration> = tests.iter().map(|&s| secs(s)).collect();
            let work = Work::of_builds(count, secs(build), &tests);
            (work.least.as_secs(), work.most.as_secs())
        };
        assert_eq!(work(0, 2, &[30, 1]), (0, 0));
        assert_eq!(work(10, 2, &[]), (20, 20));
        assert_eq!(work(10, 2, &[4]), (60, 60));
        assert_eq!(work(10, 2, &[30, 1]), (30, 330));
        let long = Work::of_builds(usize::MAX, Duration::MAX, &[Duration::MAX; 2]);
        assert_eq!(long, Work::exactly(Duration::MAX));
    }

    #[test]
    fn initial_estimate_shows_both_ends_where_they_differ() {
        let line = |least, most, jobs| {
            let work = Work {
                least: Duration::from_secs(least),
                most: Duration::from_secs(most),
            };
            let second = Duration::from_secs(1);
            format_initial_estimate(true, "mutant(s)", 100, jobs, second, second, work).unwrap()
        };
        assert!(
            line(40, 480, 1).ends_with(", est. ~40s to 8m0s, excluding timeouts)..."),
            "{}",
            line(40, 480, 1)
        );
        assert!(line(40, 480, 4).ends_with(", est. ~10s to 2m0s, excluding timeouts)..."));
        // Written alike they are one number.
        assert!(line(40, 40, 1).ends_with(", est. ~40s, excluding timeouts)..."));
        assert!(line(40, 41, 4).ends_with(", est. ~10s, excluding timeouts)..."));
    }

    #[test]
    fn tracing_says_how_many_survivors_are_done() {
        let counts = Counts {
            survived: 5,
            unable: 2,
            ..Counts::default()
        };
        assert_eq!(
            effects_line(counts, 87, ", ~40s remaining"),
            "tmt: tracing survivors: 7/87 completed (2 without a usable trace, ~40s remaining)"
        );
    }

    #[test]
    fn initial_estimate_handles_duration_max_without_panicking() {
        let msg = format_initial_estimate(
            true,
            "mutant(s)",
            1,
            1,
            Duration::from_secs(2),
            Duration::from_secs(3),
            Work::exactly(Duration::MAX),
        )
        .expect("non-empty estimate");
        assert!(
            msg.starts_with(
                "evaluating 1 mutant(s) (jobs=1, baseline build=2.0s, test=3.0s, est. ~"
            )
        );
        assert!(msg.ends_with(")..."));
    }

    #[test]
    fn initial_estimate_pict_matrix() {
        let table = include_str!("../tests/data/initial_eta.pict.tsv");
        let parse_duration = |tag: &str| match tag {
            "zero" => Duration::ZERO,
            "subsec" => Duration::from_millis(250),
            "seconds" => Duration::from_secs(12),
            "minutes" => Duration::from_secs(95),
            other => panic!("unexpected duration tag: {other}"),
        };
        let mut rows = 0usize;
        for line in table.lines().skip(1).filter(|l| !l.trim().is_empty()) {
            let cols: Vec<&str> = line.split('\t').collect();
            let [mode, mutants_tag, jobs_tag, build_tag, test_tag, quiet_tag] = cols.as_slice()
            else {
                panic!("unexpected PICT row: {line}");
            };
            rows += 1;
            let total = match *mutants_tag {
                "zero" => 0,
                "one" => 1,
                "few" => 3,
                "many" => 20,
                other => panic!("unexpected mutants tag: {other}"),
            };
            let jobs = match *jobs_tag {
                "zero" => 0,
                "one" => 1,
                "four" => 4,
                other => panic!("unexpected jobs tag: {other}"),
            };
            let baseline_build = parse_duration(build_tag);
            let baseline_test = parse_duration(test_tag);
            let enabled = match *quiet_tag {
                "false" => true,
                "true" => false,
                other => panic!("unexpected quiet tag: {other}"),
            };
            let (label, per_mutant) = match *mode {
                "probe" => ("mutant(s)", baseline_test),
                "source_rebuild" => (
                    "source mutant(s)",
                    baseline_build.saturating_add(baseline_test),
                ),
                other => panic!("unexpected mode tag: {other}"),
            };
            let total_work = per_mutant.saturating_mul(total as u32);
            let actual = format_initial_estimate(
                enabled,
                label,
                total,
                jobs,
                baseline_build,
                baseline_test,
                Work::exactly(total_work),
            );
            if !enabled || total == 0 {
                assert_eq!(actual, None, "row {rows}: {line}");
                continue;
            }
            let effective_jobs = jobs.max(1).min(total);
            let expected_est = total_work.div_f64(effective_jobs as f64);
            let expected = format!(
                "evaluating {total} {label} (jobs={effective_jobs}, baseline build={}, test={}, est. ~{}, excluding timeouts)...",
                format_measured_duration(baseline_build),
                format_measured_duration(baseline_test),
                format_approx_duration(expected_est),
            );
            assert_eq!(
                actual.as_deref(),
                Some(expected.as_str()),
                "row {rows}: {line}"
            );
        }
        assert!(rows >= 20, "expected full PICT matrix, got {rows} rows");
    }
}
