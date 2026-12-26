//! In which order the tests of a surviving mutant are recorded to see what it changes.
//!
//! One effect is enough to show where an assertion is missing, and recording can make a
//! test that computes much a hundred times slower. So the quick tests are recorded first,
//! and the slow ones only if those show nothing. A run that shows nothing decides nothing:
//! that the mutant has no effect is said after all its tests were recorded, and that its
//! effects are not known only if no run showed one.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::*;
use crate::report::EffectsMissing;

/// What a mutant changes, by test.
pub(super) type Changes = BTreeMap<String, BTreeSet<Change>>;

/// A test that took less than this while recording is not set apart from quicker ones:
/// another run of the program would cost about as much.
const SLOW_TEST: Duration = Duration::from_millis(500);

/// How many times as long as the quickest of its group a slow test takes to be recorded
/// apart from it.
const MUCH_SLOWER: u32 = 4;

/// Binaries that take less than this are recorded in the order they are in, so that small
/// differences in time do not change what a report says.
const QUICK_RUN: Duration = Duration::from_millis(250);

/// How long the names of the tests may be together that are selected where the whole binary
/// would do: Windows takes 32,767 characters on a command line.
const MAX_NAMES: usize = 16_000;

/// One recorded run of a test binary under the mutant.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct EffectRun {
    /// Index of the binary.
    pub(super) bin: usize,
    /// The tests to select, all of the binary if `None`.
    pub(super) tests: Option<Vec<String>>,
    /// How long the slowest of them took while recording.
    pub(super) cost: Duration,
    /// How long they took one after the other, where that is known of each.
    pub(super) all: Option<Duration>,
    /// Nothing of this binary comes after it.
    pub(super) last: bool,
}

impl EffectRun {
    pub(super) fn limit(&self, bin: &TestBinary) -> Duration {
        bin.mutant_limit(bin.traced.max(self.all.unwrap_or_default()))
    }
}

fn much_slower(time: Duration, quick: Duration) -> bool {
    time >= SLOW_TEST && time >= quick * MUCH_SLOWER
}

/// Puts tests in groups from quick to slow. Tests of a group take about as long, or are all
/// quick. Those whose time is not known are with the slowest.
fn by_speed(names: &[String], times: &BTreeMap<String, Duration>) -> Vec<Vec<String>> {
    let mut known: Vec<(Duration, &String)> = (names.iter())
        .filter_map(|name| Some((*times.get(name)?, name)))
        .collect();
    known.sort();
    let mut groups: Vec<(Duration, Vec<String>)> = vec![];
    for (time, name) in known {
        match groups.last_mut() {
            Some((quickest, group)) if !much_slower(time, *quickest) => group.push(name.clone()),
            _ => groups.push((time, vec![name.clone()])),
        }
    }
    let mut groups: Vec<Vec<String>> = groups.into_iter().map(|(_, group)| group).collect();
    let unknown = names.iter().filter(|name| !times.contains_key(*name));
    match groups.last_mut() {
        Some(slowest) => slowest.extend(unknown.cloned()),
        None => groups.push(unknown.cloned().collect()),
    }
    groups
}

/// The runs that show what the mutant of `job` changes, the quick ones first. Each run of a
/// binary has the tests of the ones before it too, which are quick: the last one is the run
/// of all its tests. Without them, tests that do nothing else that is recorded would leave
/// an empty trace, which cannot be told from a lost one.
pub(super) fn effect_runs(job: &Job, binaries: &[TestBinary]) -> Vec<EffectRun> {
    let mut runs = vec![];
    let none = BTreeMap::new();
    for (index, filter) in &job.tests {
        let bin = &binaries[*index];
        let times = bin.test_times.get().unwrap_or(&none);
        let run = |tests: Option<Vec<String>>, last: bool| {
            let known: Option<Vec<Duration>> = (tests.as_ref())
                .and_then(|names| names.iter().map(|name| times.get(name).copied()).collect());
            EffectRun {
                bin: *index,
                cost: (known.as_ref())
                    .and_then(|times| times.iter().max().copied())
                    .unwrap_or(bin.traced),
                all: known.map(|times| times.iter().sum()),
                tests,
                last,
            }
        };
        match filter {
            Some(names) => {
                let mut so_far = vec![];
                for group in by_speed(names, times) {
                    so_far.extend(group);
                    so_far.sort();
                    runs.push(run(Some(so_far.clone()), so_far.len() == names.len()));
                }
            }
            None => {
                // More tests than can be selected, or some that go by no name. A few quick
                // ones that reach the place may do.
                if times.is_empty() {
                    runs.push(run(None, true));
                    continue;
                }
                let mut reached = HashSet::new();
                bin.trace.site_reached_by(job.site, |name| {
                    if let Some(name) = bin.tests.get(name) {
                        reached.insert(name);
                    }
                    false // Visit every trace map.
                });
                let mut reaching: Vec<(Duration, &String)> = reached
                    .into_iter()
                    .filter_map(|name| Some((*times.get(name)?, name)))
                    .collect();
                reaching.sort();
                reaching.truncate(MAX_TEST_FILTERS);
                let mut length = 0;
                let names: Vec<String> = (reaching.into_iter().map(|(_, name)| name.clone()))
                    .take_while(|name| {
                        length += name.len() + 1;
                        length <= MAX_NAMES
                    })
                    .collect();
                if matches!(bin.runner, Runner::Exe(_)) && !names.is_empty() {
                    let mut quickest = by_speed(&names, times).swap_remove(0);
                    quickest.sort();
                    let quick = run(Some(quickest), false);
                    if much_slower(bin.traced, quick.cost) {
                        runs.push(quick);
                    }
                }
                runs.push(run(None, true));
            }
        }
    }
    // Stable: the runs of one binary stay in their order.
    runs.sort_by_key(|run| {
        let quicks = run.cost.as_millis() / QUICK_RUN.as_millis();
        quicks.checked_ilog2().map_or(0, |power| power + 1)
    });
    runs
}

/// Records `runs` one after the other until one shows an effect. Only the last run of a
/// binary says that its tests could not be compared.
pub(super) fn first_effects(
    runs: &[EffectRun],
    mut record: impl FnMut(&EffectRun) -> Result<std::result::Result<Changes, EffectsMissing>>,
) -> Result<std::result::Result<Changes, EffectsMissing>> {
    let mut missing = None;
    for run in runs {
        match record(run)? {
            Ok(changes) if !changes.is_empty() => return Ok(Ok(changes)),
            Err(EffectsMissing::Budget) => return Ok(Err(EffectsMissing::Budget)),
            Err(why) if run.last => missing = missing.or(Some(why)),
            Ok(_) | Err(_) => {}
        }
    }
    Ok(missing.map_or_else(|| Ok(Changes::new()), Err))
}

/// The name of the test that a line of libtest's output says has ended.
fn ended_test(line: &str) -> Option<&str> {
    let (name, outcome) = line.trim_end().strip_prefix("test ")?.split_once(" ... ")?;
    let ended = ["ok", "ignored", "FAILED"]
        .iter()
        .any(|o| outcome.starts_with(o));
    let name = name.split_once(" - ").map_or(name, |(name, _)| name);
    ended.then_some(name)
}

/// Says that a run is over however it ends: whoever watches it is waited for.
pub(super) struct DoneOnDrop<'a>(pub(super) &'a AtomicBool);

impl Drop for DoneOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Reads the output of a running libtest program as it grows, until `done`, and notes when
/// each test ended, counted from `started`.
pub(super) fn watch_tests(
    path: &Path,
    started: Instant,
    done: &AtomicBool,
) -> Vec<(String, Duration)> {
    const LONGEST_LINE: usize = 4096;
    let mut ends = vec![];
    let Ok(mut file) = fs::File::open(path) else {
        return ends;
    };
    let mut line: Vec<u8> = vec![];
    let mut read = 0;
    loop {
        let finished = done.load(Ordering::Acquire);
        // Only what is there now: a program that writes without an end is not followed.
        let Ok(length) = file.metadata().map(|meta| meta.len()) else {
            return ends;
        };
        let now = started.elapsed();
        let mut chunk = [0u8; 16 << 10];
        while read < length {
            // What comes after that was not there `now`.
            let left = usize::try_from(length - read).unwrap_or(usize::MAX);
            let wanted = left.min(chunk.len());
            let count = match file.read(&mut chunk[..wanted]) {
                Ok(count) if count > 0 => count,
                _ => break,
            };
            read += count as u64;
            for &byte in &chunk[..count] {
                if byte == b'\n' {
                    if let Some(name) = std::str::from_utf8(&line).ok().and_then(ended_test) {
                        ends.push((name.to_string(), now));
                    }
                    line.clear();
                } else if line.len() < LONGEST_LINE {
                    line.push(byte);
                }
            }
        }
        if finished {
            return ends;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How long each test took, from when they ended. libtest starts the tests in the order of
/// their names, on `threads` threads: the first ones at once, and each other one when one
/// has ended.
pub(super) fn times_from_ends(
    ends: &[(String, Duration)],
    threads: usize,
) -> BTreeMap<String, Duration> {
    let ended: BTreeMap<&String, Duration> = ends.iter().map(|(name, at)| (name, *at)).collect();
    (ended.into_iter().enumerate())
        .map(|(position, (name, end))| {
            let start = position
                .checked_sub(threads)
                .map_or(Duration::ZERO, |freed| ends[freed].1);
            (name.clone(), end.saturating_sub(start))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUICK: Duration = Duration::from_millis(20);
    const SLOW: Duration = Duration::from_secs(60);

    fn times(of: &[(&str, u64)]) -> BTreeMap<String, Duration> {
        (of.iter())
            .map(|(name, millis)| (name.to_string(), Duration::from_millis(*millis)))
            .collect()
    }

    fn names(of: &[&str]) -> Vec<String> {
        of.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn tests_are_grouped_by_how_long_they_take() {
        let groups = |of: &[(&str, u64)]| {
            let names: Vec<String> = of.iter().map(|(name, _)| name.to_string()).collect();
            by_speed(&names, &times(of))
        };
        // Quick ones stay together, however much they differ.
        assert_eq!(groups(&[("b", 1), ("a", 499)]), [names(&["b", "a"])]);
        assert_eq!(
            groups(&[("b", 1), ("a", 500)]),
            [names(&["b"]), names(&["a"])]
        );
        // Slow ones too, unless one is much slower.
        assert_eq!(groups(&[("a", 1000), ("b", 3999)]), [names(&["a", "b"])]);
        assert_eq!(
            groups(&[("c", 60_000), ("b", 4000), ("a", 10), ("d", 900)]),
            [names(&["a"]), names(&["d"]), names(&["b"]), names(&["c"])]
        );
        // One whose time is not known may be the slowest.
        assert_eq!(
            by_speed(
                &names(&["a", "b", "c"]),
                &times(&[("a", 10), ("b", 60_000)])
            ),
            [names(&["a"]), names(&["b", "c"])]
        );
        assert_eq!(
            by_speed(&names(&["b", "a"]), &times(&[])),
            [names(&["b", "a"])]
        );
    }

    #[test]
    fn the_output_of_libtest_tells_when_tests_ended() {
        for (line, name) in [
            ("test tests::a ... ok", Some("tests::a")),
            ("test tests::a ... ok\r", Some("tests::a")),
            ("test tests::a - should panic ... ok", Some("tests::a")),
            ("test tests::a ... ok <0.012s>", Some("tests::a")),
            (
                "test tests::a ... ignored, needs ... time",
                Some("tests::a"),
            ),
            ("test tests::a has been running for over 60 seconds", None),
            ("test result: ok. 3 passed; 0 failed", None),
            ("running 3 tests", None),
            ("", None),
        ] {
            assert_eq!(ended_test(line), name, "{line:?}");
        }
        // On two threads `a` and `b` start at once, `c` when `b` ends, `d` when `a` does.
        let ends: Vec<(String, Duration)> = [("b", 100), ("a", 300), ("d", 350), ("c", 900)]
            .map(|(name, at)| (name.to_string(), Duration::from_millis(at)))
            .into();
        assert_eq!(
            times_from_ends(&ends, 2),
            times(&[("a", 300), ("b", 100), ("c", 800), ("d", 50)])
        );
        assert_eq!(
            times_from_ends(&ends, 8),
            times(&[("a", 300), ("b", 100), ("c", 900), ("d", 350)])
        );
        assert_eq!(times_from_ends(&[], 2), times(&[]));
    }

    #[test]
    fn the_output_is_read_while_the_tests_run() {
        let dir = tempdir("watch");
        let log = dir.join("log");
        fs::write(&log, "\nrunning 2 tests\ntest a ... ok\ntest b ...").unwrap();
        let done = AtomicBool::new(false);
        let started = Instant::now();
        let (begin, begun) = std::sync::mpsc::channel();
        let ends = std::thread::scope(|scope| {
            let watch = scope.spawn(|| {
                begin.send(()).unwrap();
                watch_tests(&log, started, &done)
            });
            begun.recv().unwrap();
            {
                let _done = DoneOnDrop(&done);
                std::thread::sleep(Duration::from_millis(400));
                let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
                let long = "x".repeat(100_000);
                std::io::Write::write_all(&mut file, format!(" ok\n{long}\n").as_bytes()).unwrap();
            }
            watch.join().unwrap()
        });
        let seen: Vec<&str> = ends.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(seen, ["a", "b"]);
        assert!(ends[1].1 >= Duration::from_millis(400), "{ends:?}");
        assert!(ends[0].1 <= ends[1].1, "{ends:?}");
        assert!(watch_tests(&dir.join("none"), started, &done).is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    fn tempdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tmt-effects-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A binary with these tests, all of which reach site 7.
    fn binary(of: &[(&str, Duration)], known: bool) -> TestBinary {
        let mut trace = String::new();
        for (name, _) in of {
            trace.push_str(&format!("R\t7\t{name}\t1\n"));
        }
        let test_times = std::sync::OnceLock::new();
        if known {
            let of = of.iter().map(|(name, time)| (name.to_string(), *time));
            test_times.set(of.collect()).unwrap();
        }
        TestBinary {
            name: "unit".into(),
            cwd: PathBuf::new(),
            marks: PathBuf::new(),
            git_ceiling: PathBuf::new(),
            work_lock: None,
            tests: of.iter().map(|(name, _)| name.to_string()).collect(),
            runner: Runner::Exe(PathBuf::new()),
            baseline: Duration::from_secs(1),
            untraced_baseline: None,
            timeout_diagnostic: std::sync::Once::new(),
            traced: of.iter().map(|(_, time)| *time).max().unwrap_or_default(),
            timeout: None,
            wrapper_grace: Duration::ZERO,
            wrapper_grace_counter: None,
            report_slow: false,
            disable_proptest_persistence: false,
            baseline_threads: None,
            filtered_timings: Default::default(),
            test_times,
            trace: Trace::parse(&trace),
            effects_baseline: std::sync::OnceLock::new(),
        }
    }

    /// What recording these tests in one run comes to.
    fn outcome(kinds: &[(&str, &str)]) -> std::result::Result<Changes, EffectsMissing> {
        if kinds.iter().any(|(_, kind)| *kind == "timeout") {
            return Err(EffectsMissing::Timeout);
        }
        if kinds.iter().all(|(_, kind)| *kind == "empty") {
            return Err(EffectsMissing::IncompleteTrace);
        }
        Ok((kinds.iter())
            .filter(|(_, kind)| *kind == "effect")
            .map(|(test, _)| {
                let change = Change::NowRuns { site: 1 };
                (test.to_string(), BTreeSet::from([change]))
            })
            .collect())
    }

    #[test]
    fn the_order_of_effects_matches_the_coverage_table() {
        let table = include_str!("../../tests/data/effect_order.pict.tsv");
        let mut rows = 0;
        for line in table.lines().skip(1) {
            rows += 1;
            let [quick, slow, place, selection, known] =
                line.trim_end().split('\t').collect::<Vec<_>>()[..]
            else {
                panic!("{line}");
            };
            let known = known == "known";
            // The slow test comes first by name.
            let binaries = match place {
                "one_binary" => vec![binary(&[("quick", QUICK), ("long", SLOW)], known)],
                "quick_first" => vec![
                    binary(&[("quick", QUICK)], known),
                    binary(&[("long", SLOW)], known),
                ],
                _ => vec![
                    binary(&[("long", SLOW)], known),
                    binary(&[("quick", QUICK)], known),
                ],
            };
            let job = Job {
                site: 7,
                mutation: Mutation::Negate,
                tests: (binaries.iter().enumerate())
                    .map(|(at, bin)| {
                        let filter = (selection == "names").then(|| {
                            let names: Vec<String> = bin.tests.iter().cloned().collect();
                            names
                        });
                        (at, filter)
                    })
                    .collect(),
            };
            let kind = |test: &str| if test == "quick" { quick } else { slow };
            let whole = |bin: &TestBinary| {
                let kinds: Vec<_> = (bin.tests.iter()).map(|t| (t.as_str(), kind(t))).collect();
                outcome(&kinds)
            };

            let runs = effect_runs(&job, &binaries);
            // Whatever is left out, the last run of a binary is the run of all its tests.
            for (at, filter) in &job.tests {
                let of_binary: Vec<_> = runs.iter().filter(|run| run.bin == *at).collect();
                let (last, before) = of_binary.split_last().unwrap();
                assert!(last.last && before.iter().all(|run| !run.last), "{line}");
                assert_eq!(&last.tests, filter, "{line}");
            }

            let mut recorded: Vec<BTreeSet<String>> = vec![];
            let found = first_effects(&runs, |run| {
                let tests = match &run.tests {
                    Some(names) => names.iter().cloned().collect(),
                    None => binaries[run.bin].tests.clone(),
                };
                let kinds: Vec<_> = tests.iter().map(|t| (t.as_str(), kind(t))).collect();
                let come_to = outcome(&kinds);
                recorded.push(tests);
                Ok(come_to)
            })
            .unwrap();

            // The verdict is that of recording everything, but for effects that a quick
            // test shows where a slow one spoils the whole run.
            let of_each: Vec<_> = binaries.iter().map(whole).collect();
            let any = |found: &std::result::Result<Changes, EffectsMissing>| {
                found.as_ref().is_ok_and(|changes| !changes.is_empty())
            };
            let told_apart = place != "one_binary" || known;
            if of_each.iter().any(any) || (quick == "effect" && told_apart) {
                assert!(any(&found), "{line}: {found:?}");
            } else if let Some(Err(why)) = of_each.iter().find(|each| each.is_err()) {
                assert!(found.is_err(), "{line}: {found:?}");
                if of_each.len() == 1 {
                    assert_eq!(found, Err(*why), "{line}");
                }
            } else {
                assert_eq!(found, Ok(Changes::new()), "{line}");
            }

            // The slow test is not run where the quick one shows an effect.
            let ran_slow = recorded.iter().any(|tests| tests.contains("long"));
            if quick == "effect" && told_apart {
                assert!(!ran_slow, "{line}: {recorded:?}");
                assert_eq!(recorded.len(), 1, "{line}: {recorded:?}");
            } else {
                assert!(ran_slow, "{line}: {recorded:?}");
            }
        }
        assert!(rows >= 48, "{rows}");
    }

    #[test]
    fn whole_binary_shortlist_deduplicates_and_breaks_ties_by_name() {
        let names: Vec<_> = (0..202).map(|i| format!("test_{i:03}")).collect();
        let mut bin = binary(
            &names
                .iter()
                .map(|s| (s.as_str(), QUICK))
                .collect::<Vec<_>>(),
            true,
        );
        bin.traced = SLOW;
        bin.tests.remove("test_000");
        bin.trace
            .reach
            .entry(7)
            .or_default()
            .insert("test_001".into());
        let job = Job {
            site: 7,
            mutation: Mutation::Negate,
            tests: vec![(0, None)],
        };
        let runs = effect_runs(&job, &[bin]);
        assert_eq!(runs[0].tests.as_deref(), Some(&names[1..=200]));
        assert_eq!(runs[1].tests, None);
    }

    #[test]
    fn a_program_with_a_harness_of_its_own_is_run_whole() {
        let mut bin = binary(&[("quick", QUICK), ("long", SLOW)], true);
        bin.runner = Runner::Custom {
            exe: PathBuf::new(),
            wrapper: None,
        };
        let job = Job {
            site: 7,
            mutation: Mutation::Negate,
            tests: vec![(0, None)],
        };
        let runs = effect_runs(&job, &[bin]);
        assert_eq!(runs.len(), 1);
        assert_eq!((&runs[0].tests, runs[0].last), (&None, true));
    }
}
