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

/// Formats the initial evaluation estimate emitted before running a batch of mutants.
///
/// `total_work` is the estimated aggregate serial work across all `total` mutants
/// (for probe evaluation, the sum of per-job test durations; for source rebuilds,
/// `total * (baseline_build + baseline_test)`).
/// Returns `None` when progress reporting is disabled or `total == 0`.
pub(crate) fn format_initial_estimate(
    enabled: bool,
    label: &str,
    total: usize,
    jobs: usize,
    baseline_build: Duration,
    baseline_test: Duration,
    total_work: Duration,
) -> Option<String> {
    if !enabled || total == 0 {
        return None;
    }
    let effective_jobs = jobs.max(1).min(total);
    let est = div_duration_usize(total_work, effective_jobs);
    Some(format!(
        "evaluating {total} {label} (jobs={effective_jobs}, baseline build={}, test={}, est. ~{})...",
        format_measured_duration(baseline_build),
        format_measured_duration(baseline_test),
        format_approx_duration(est),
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
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    failed: usize,
    timed_out: usize,
    survived: usize,
    unable: usize,
    cached: usize,
}

impl Counts {
    fn completed(self) -> usize {
        self.failed + self.timed_out + self.survived + self.unable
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
    let started = Instant::now();
    track_with_reporter(enabled, total, UPDATE_INTERVAL, run, |counts| {
        let eta = format_eta(counts.completed(), counts.cached, total, started.elapsed());
        eprintln!(
            "tmt: {label}: {}/{total} completed ({} failed, {} timed out, {} survived, {} unevaluated{eta})",
            counts.completed(),
            counts.failed,
            counts.timed_out,
            counts.survived,
            counts.unable,
        );
    })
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

pub(crate) fn track_timeout_rechecks<T>(
    enabled: bool,
    total: usize,
    run: impl FnOnce(&Progress) -> T,
) -> T {
    let started = Instant::now();
    track_with_reporter(enabled, total, UPDATE_INTERVAL, run, |counts| {
        let eta = format_eta(counts.completed(), counts.cached, total, started.elapsed());
        eprintln!(
            "tmt: serial timeout rechecks: {}/{} completed ({} pending, {} confirmed, {} recovered, {} unevaluated{eta})",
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
    fn initial_estimate_handles_duration_max_without_panicking() {
        let msg = format_initial_estimate(
            true,
            "mutant(s)",
            1,
            1,
            Duration::from_secs(2),
            Duration::from_secs(3),
            Duration::MAX,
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
                total_work,
            );
            if !enabled || total == 0 {
                assert_eq!(actual, None, "row {rows}: {line}");
                continue;
            }
            let effective_jobs = jobs.max(1).min(total);
            let expected_est = total_work.div_f64(effective_jobs as f64);
            let expected = format!(
                "evaluating {total} {label} (jobs={effective_jobs}, baseline build={}, test={}, est. ~{})...",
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
