mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;

fn write(path: &Path, relative: &str, content: &str) {
    let path = path.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn temp_crate(name: &str, lib_rs: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if path.exists() {
        fs::remove_dir_all(&path).unwrap();
    }
    fs::create_dir_all(path.join("src")).unwrap();
    write(
        &path,
        "Cargo.toml",
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[workspace]\n"
        ),
    );
    write(&path, "src/lib.rs", lib_rs);
    path
}

fn tmt_command(path: &Path, args: &[&str]) -> Command {
    let mut command = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"));
    command.arg(path).args(args);
    command
}

#[cfg(unix)]
fn send_signal(pid: u32, sig: i32) -> i32 {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe { kill(pid as i32, sig) }
}

/// The test checks how cargo-tmt handles `signals`, not what it inherits: a test run
/// started in the background by a shell without job control (`cargo test ... &`) has
/// SIGINT and SIGQUIT ignored, and cargo-tmt rightly keeps an ignore it inherits.
#[cfg(unix)]
fn with_default_disposition<'a>(
    command: &'a mut Command,
    signals: &'static [i32],
) -> &'a mut Command {
    use std::os::unix::process::CommandExt as _;
    unsafe extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
    }
    // SAFETY: `signal` is async-signal-safe and nothing is allocated; SIG_DFL = 0.
    unsafe {
        command.pre_exec(move || {
            for &sig in signals {
                signal(sig, 0);
            }
            Ok(())
        })
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    const EPERM: i32 = 1;
    let rc = send_signal(pid, 0);
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(EPERM)
}

#[cfg(unix)]
fn wait_for_pid_file(path: &Path, timeout: Duration) -> u32 {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
            && pid > 1
        {
            return pid;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "timed out waiting for active worker PID file {}",
        path.display()
    );
}

/// Returns how long `cargo tmt` took to exit after the SIGINT.
#[cfg(unix)]
fn run_sigint_reap_scenario(name: &str, ignore_sigterm: bool) -> Duration {
    let marker = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-worker.pid"));
    let _ = fs::remove_file(&marker);
    let ignore_term_code = if ignore_sigterm {
        r#"
            unsafe extern "C" {
                fn signal(sig: i32, handler: usize) -> usize;
            }
            // SIGTERM = 15, SIG_IGN = 1
            unsafe { signal(15, 1) };
        "#
    } else {
        ""
    };
    let lib_rs = format!(
        r#"
pub fn positive(x: i32) -> bool {{
    x > 0
}}

#[test]
fn blocks_under_mutant_only() {{
    if positive(1) {{
        return;
    }}
    {ignore_term_code}
    let tmp = "{marker}.tmp";
    std::fs::write(tmp, format!("{{}}\n", std::process::id())).unwrap();
    std::fs::rename(tmp, "{marker}").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(60));
}}
"#,
        marker = marker.display(),
        ignore_term_code = ignore_term_code,
    );
    let pkg = temp_crate(name, &lib_rs);
    let work = pkg.join("work");
    let work_str = work.to_str().unwrap();

    let mut command = tmt_command(
        &pkg,
        &[
            "--no-config",
            "--no-effects",
            "--work-dir",
            work_str,
            "--timeout",
            "60",
            "--json",
        ],
    );
    let mut child = with_default_disposition(&mut command, &[2])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let worker_pid = wait_for_pid_file(&marker, Duration::from_secs(45));
    assert!(
        process_alive(worker_pid),
        "expected mutant test worker {worker_pid} to be alive before SIGINT"
    );

    // While the worker is alive, mutual exclusion on the work directory must hold.
    let contended = tmt_command(&pkg, &["--no-config", "--work-dir", work_str, "--json"])
        .output_within_limit()
        .unwrap();
    assert!(
        !contended.status.success(),
        "second run must be rejected while work directory is locked"
    );
    let contended_err = String::from_utf8_lossy(&contended.stderr);
    assert!(
        contended_err.contains("another tmt run is using"),
        "expected lock contention message, got: {contended_err}"
    );

    let sigint_sent = Instant::now();
    assert_eq!(send_signal(child.id(), 2), 0, "sending SIGINT to cargo-tmt");

    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if sigint_sent.elapsed() > Duration::from_secs(15) {
            let _ = child.kill();
            let _ = child.wait();
            if process_alive(worker_pid) {
                let _ = send_signal(worker_pid, 9);
            }
            panic!("cargo-tmt did not exit within 15s after SIGINT");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let elapsed = sigint_sent.elapsed();
    assert_eq!(
        status.code(),
        Some(130),
        "expected exit code 130 on SIGINT, got {status:?}"
    );
    if ignore_sigterm {
        // A lower bound cannot be missed by a loaded machine: the worker that ignores
        // SIGTERM is only killed once the grace period is over.
        assert!(
            elapsed >= Duration::from_secs(2),
            "a worker that ignores SIGTERM is given the whole grace period (took {elapsed:?})"
        );
    }

    // The owned test subprocess must already be gone (reaped before CLI exit).
    assert!(
        !process_alive(worker_pid),
        "mutant worker {worker_pid} survived after cargo-tmt exited"
    );

    // A follow-on invocation must now acquire the work directory cleanly.
    let follow_on = tmt_command(&pkg, &["--no-config", "--work-dir", work_str, "--list"])
        .output_within_limit()
        .unwrap();
    assert!(
        follow_on.status.success(),
        "follow-on invocation failed to acquire work directory: {}",
        String::from_utf8_lossy(&follow_on.stderr)
    );
    let _ = fs::remove_file(&marker);
    elapsed
}

/// Both workers are reaped and the lock is released. The one that obeys SIGTERM is not
/// waited for as long as the one that ignores it: the two are measured on the same
/// machine one after the other, so the comparison holds whatever the load is, where a
/// fixed number of milliseconds would not.
#[cfg(unix)]
#[test]
fn sigint_reaps_active_mutant_worker_and_waits_out_the_grace_only_if_it_ignores_sigterm() {
    let obeying = run_sigint_reap_scenario("sigint-reap-obey-term", false);
    let ignoring = run_sigint_reap_scenario("sigint-reap-ignore-term", true);
    assert!(
        obeying < ignoring,
        "a worker that obeys SIGTERM ({obeying:?}) must not be waited for as long as one that ignores it ({ignoring:?})"
    );
}

#[test]
fn baseline_timeout_reports_structured_diagnostic_and_forbids_partial_trace() {
    let lib_rs = r#"
pub fn check(x: i32) -> bool {
    x > 0
}

#[test]
fn fast_test() {
    assert!(check(1));
    assert!(!check(0));
}

#[test]
fn slow_test() {
    std::thread::sleep(std::time::Duration::from_secs(3));
    assert!(check(5));
}
"#;
    let pkg = temp_crate("baseline-timeout-diag", lib_rs);
    let work = pkg.join("work");
    let work_str = work.to_str().unwrap();

    // Explicit --baseline-timeout 1 should fail the baseline stage on slow_test,
    // emit structured rerun diagnostics, and never report a partial baseline as complete.
    let out = tmt_command(
        &pkg,
        &[
            "--no-config",
            "--lib",
            "--no-effects",
            "--baseline-timeout",
            "1",
            "--timeout",
            "10",
            "--work-dir",
            work_str,
            "--json",
        ],
    )
    .output_within_limit()
    .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit 1 on baseline timeout"
    );
    let stdout_json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "expected structured baseline_failed JSON on --json stdout: {e}\n{}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    assert_eq!(stdout_json["evaluation"], "baseline_failed");
    assert!(
        stdout_json.get("findings").is_none() && stdout_json.get("mutants_run").is_none(),
        "partial baseline must never emit mutation findings: {stdout_json:#}"
    );
    assert_eq!(stdout_json["baseline_timeout"]["test"], "slow_test");
    let stderr = String::from_utf8_lossy(&out.stderr);
    for expected in [
        "baseline timeout",
        "baseline_trace",
        "slow_test",
        "budget 1s",
        "partial baseline",
        "baseline-timeout.json",
        "--include-test slow_test",
        "--exclude-test slow_test",
    ] {
        assert!(
            stderr.contains(expected),
            "stderr missing `{expected}`:\n{stderr}"
        );
    }

    let diag_path = work.join("baseline-timeout.json");
    let diag: Value = serde_json::from_str(&fs::read_to_string(&diag_path).unwrap()).unwrap();
    assert_eq!(diag["schema_version"], 1);
    assert_eq!(diag["package"], "baseline-timeout-diag");
    assert_eq!(diag["stage"], "baseline_trace");
    assert_eq!(diag["test"], "slow_test");
    assert_eq!(diag["budget_seconds"], 1);
    assert_eq!(diag["partial_baseline"], true);
    assert_eq!(diag["total_baselines"], 2);
    assert!(
        diag["elapsed_seconds"].as_f64().unwrap() >= 0.9,
        "unexpected elapsed_seconds: {diag:#}"
    );
    assert_eq!(
        diag["rerun_args"],
        serde_json::json!(["--include-test", "slow_test"])
    );
    assert_eq!(
        diag["exclude_args"],
        serde_json::json!(["--exclude-test", "slow_test"])
    );

    // Using the emitted exclude_args lets the remaining tests complete cleanly.
    let exclude_args: Vec<String> = diag["exclude_args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let mut rerun_args = vec![
        "--no-config".to_string(),
        "--lib".to_string(),
        "--no-effects".to_string(),
        "--baseline-timeout".to_string(),
        "1".to_string(),
        "--work-dir".to_string(),
        work_str.to_string(),
        "--json".to_string(),
    ];
    rerun_args.extend(exclude_args);
    let rerun_refs: Vec<&str> = rerun_args.iter().map(String::as_str).collect();
    let rerun = tmt_command(&pkg, &rerun_refs)
        .output_within_limit()
        .unwrap();
    assert_eq!(
        rerun.status.code(),
        Some(0),
        "rerun excluding slow_test should pass: {}",
        String::from_utf8_lossy(&rerun.stderr)
    );
    let report: Value = serde_json::from_slice(&rerun.stdout).unwrap();
    assert_eq!(report["analysis"]["baseline_timeout_seconds"], 1);
    assert!(
        !diag_path.exists(),
        "stale baseline-timeout.json should be removed on a successful run"
    );

    // Config file `baseline_timeout = 1` triggers the same failure; CLI override lifts it.
    write(&pkg, "tmt.toml", "baseline_timeout = 1\nlib = true\n");
    let cfg_fail = tmt_command(&pkg, &["--no-effects", "--work-dir", work_str, "--json"])
        .output_within_limit()
        .unwrap();
    assert_eq!(cfg_fail.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&cfg_fail.stderr).contains("budget 1s"),
        "expected config baseline_timeout to apply: {}",
        String::from_utf8_lossy(&cfg_fail.stderr)
    );

    let cli_override = tmt_command(
        &pkg,
        &[
            "--no-effects",
            "--baseline-timeout",
            "10",
            "--work-dir",
            work_str,
            "--json",
        ],
    )
    .output_within_limit()
    .unwrap();
    assert_eq!(
        cli_override.status.code(),
        Some(0),
        "CLI --baseline-timeout 10 should override tmt.toml: {}",
        String::from_utf8_lossy(&cli_override.stderr)
    );
    let override_report: Value = serde_json::from_slice(&cli_override.stdout).unwrap();
    assert_eq!(override_report["analysis"]["baseline_timeout_seconds"], 10);

    // Source-only mode reports stage `baseline_untraced`.
    let source_only = tmt_command(
        &pkg,
        &[
            "--no-config",
            "--source-only",
            "--lib",
            "--baseline-timeout",
            "1",
            "--work-dir",
            work_str,
            "--json",
        ],
    )
    .output_within_limit()
    .unwrap();
    assert_eq!(source_only.status.code(), Some(1));
    let source_diag: Value =
        serde_json::from_str(&fs::read_to_string(&diag_path).unwrap()).unwrap();
    assert_eq!(source_diag["stage"], "baseline_untraced");
    assert_eq!(source_diag["partial_baseline"], true);
}

#[test]
fn baseline_jobs_preserve_grouped_and_isolated_campaigns() {
    let mut rows = include_str!("data/grouped-baseline-jobs.pict.tsv").lines();
    assert_eq!(rows.next(), Some("runner\tworkers\toutcome"));
    let mut passing = std::collections::BTreeMap::new();
    for row in rows {
        let [runner, workers, outcome]: [&str; 3] =
            row.split('\t').collect::<Vec<_>>().try_into().unwrap();
        let pkg = temp_crate(
            "baseline-workers",
            "pub fn positive(value: i32) -> bool { value > 0 }\n",
        );
        let first = match outcome {
            "pass" => "",
            "trace_failure" => "panic!(\"traced baseline failed\");",
            "timing_failure" => {
                r#"
                assert!(std::env::var_os("TMT_TRACE").is_some(), "untraced baseline failed");
                std::thread::sleep(std::time::Duration::from_millis(2200));
            "#
            }
            _ => panic!("unexpected outcome: {outcome}"),
        };
        for (own, peer, extra) in [("first", "second", first), ("second", "first", "")] {
            write(
                &pkg,
                &format!("tests/{own}.rs"),
                &format!(
                    r#"
#[test]
fn baseline() {{
    assert!(!baseline_workers::positive(0));
    assert!(baseline_workers::positive(1));
    if std::env::var_os("CHECK_BASELINE_OVERLAP").is_some()
        && std::env::var_os("TMT_TRACE").is_some()
    {{
        std::fs::write(".{own}-baseline-started", b"ready").unwrap();
        let start = std::time::Instant::now();
        while !std::path::Path::new(".{peer}-baseline-started").is_file() {{
            assert!(start.elapsed().as_secs() < 5, "the other baseline did not start");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }}
    }}
    {extra}
}}
"#,
                ),
            );
        }
        let mut command = tmt_command(
            &pkg,
            &[
                "--no-config",
                "--no-effects",
                "--baseline-jobs",
                workers,
                "--json",
                "--quiet",
            ],
        );
        if runner == "isolated" {
            command.arg("--isolate-tests");
        }
        if workers == "2" && outcome == "pass" {
            command.env("CHECK_BASELINE_OVERLAP", "1");
        }
        let out = command.output_within_limit().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let mut report: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|err| panic!("{row}: {err}\n{stderr}"));
        if outcome == "pass" {
            let code = out.status.code().unwrap();
            assert!(matches!(code, 0 | 2), "{row}: {stderr}\n{report}");
            assert!(report["mutants_run"].as_u64().unwrap_or(0) > 0, "{row}");
            report["analysis"]
                .as_object_mut()
                .unwrap()
                .remove("baseline_jobs");
            // How long it took is the one thing that two runs do not have in common.
            let timings = report.as_object_mut().unwrap().remove("timings");
            assert!(timings.is_some(), "{row}: {report}");
            let result = (code, report);
            if let Some(previous) = passing.insert(runner, result.clone()) {
                assert_eq!(result, previous, "{row}");
            }
        } else {
            assert_eq!(out.status.code(), Some(1), "{row}: {stderr}");
            let stage = if outcome == "trace_failure" {
                "baseline_trace"
            } else {
                "baseline_untraced"
            };
            assert_eq!(report["evaluation"], "baseline_failed", "{row}: {report}");
            assert_eq!(
                report["baseline_failure"]["stage"], stage,
                "{row}: {report}"
            );
            assert!(report.get("findings").is_none(), "{row}: {report}");
        }
    }
    assert_eq!(passing.len(), 2);
}

#[test]
fn parallel_baseline_timeouts_keep_stderr_and_diagnostic_json_consistent() {
    let lib_rs = r#"
pub fn check(x: i32) -> bool {
    x > 0
}

#[test]
fn slow_a() {
    // Reach a probe first, then exceed the 1s budget.
    assert!(check(1));
    std::thread::sleep(std::time::Duration::from_secs(3));
}

#[test]
fn slow_b() {
    assert!(check(2));
    std::thread::sleep(std::time::Duration::from_secs(3));
}
"#;
    let pkg = temp_crate("parallel-baseline-timeout-sync", lib_rs);
    let work = pkg.join("work");
    let work_str = work.to_str().unwrap();

    let out = tmt_command(
        &pkg,
        &[
            "--no-config",
            "--lib",
            "--baseline-jobs",
            "2",
            "--baseline-timeout",
            "1",
            "--no-effects",
            "--work-dir",
            work_str,
            "--json",
        ],
    )
    .output_within_limit()
    .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stdout_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stdout_json["evaluation"], "baseline_failed");
    assert!(stdout_json.get("findings").is_none());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let diag: Value =
        serde_json::from_str(&fs::read_to_string(work.join("baseline-timeout.json")).unwrap())
            .unwrap();
    assert_eq!(stdout_json["baseline_timeout"], diag);
    let diag_test = diag["test"].as_str().unwrap();
    let diag_log = diag["log"].as_str().unwrap();
    assert!(
        stderr.contains(&format!("test `{diag_test}`")),
        "stderr and diagnostic JSON disagreed on test `{diag_test}`:\n{stderr}"
    );
    assert!(
        stderr.contains("--baseline-timeout"),
        "expected --baseline-timeout hint in stderr:\n{stderr}"
    );
    assert!(
        stderr.contains(diag_log),
        "stderr and diagnostic JSON disagreed on log `{diag_log}`:\n{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn sigterm_stops_worker_reaps_lock_and_exits_143_with_checkpoint_hint() {
    run_terminating_signal_scenario("sigterm-reap", 15, "SIGTERM", 143, None);
}

/// A closed terminal or a dropped SSH connection sends SIGHUP. Without a handler the
/// tool would die at once and leave its worker (in a process group of its own) running
/// with the work directory's lock.
#[cfg(unix)]
#[test]
fn sighup_stops_worker_reaps_lock_and_exits_129() {
    run_terminating_signal_scenario("sighup-reap", 1, "SIGHUP", 129, None);
}

#[cfg(unix)]
#[test]
fn sigquit_stops_worker_reaps_lock_and_exits_131() {
    run_terminating_signal_scenario("sigquit-reap", 3, "SIGQUIT", 131, None);
}

/// Under `nohup` SIGHUP is ignored when the tool starts, and the run is meant to
/// survive the hangup: the tool must not replace that with its own handler.
#[cfg(unix)]
#[test]
fn a_sighup_that_was_ignored_at_startup_does_not_stop_the_run() {
    run_terminating_signal_scenario("sighup-ignored", 15, "SIGTERM", 143, Some((1, "SIGHUP")));
}

/// A shell without job control starts a background command with SIGQUIT (and SIGINT)
/// ignored; the tool keeps an inherited ignore of SIGQUIT too.
#[cfg(unix)]
#[test]
fn a_sigquit_that_was_ignored_at_startup_does_not_stop_the_run() {
    run_terminating_signal_scenario("sigquit-ignored", 15, "SIGTERM", 143, Some((3, "SIGQUIT")));
}

/// Sends `signal` while a mutant's test worker is running and checks the cooperative
/// stop. The signals sent start out with their default disposition, whatever the test
/// run inherited. With `ignored`, that signal is ignored at startup (as `nohup` does
/// for SIGHUP) and one is sent first: the run must go on (the worker stays alive), and
/// the `signal` that follows is then the first one recorded.
#[cfg(unix)]
fn run_terminating_signal_scenario(
    name: &str,
    signal: i32,
    signal_name: &str,
    exit_code: i32,
    ignored: Option<(i32, &str)>,
) {
    let marker = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-worker.pid"));
    let _ = fs::remove_file(&marker);
    let lib_rs = format!(
        r#"
pub fn positive(x: i32) -> bool {{
    x > 0
}}

#[test]
fn blocks_under_mutant_only() {{
    if positive(1) {{
        return;
    }}
    let tmp = "{marker}.tmp";
    std::fs::write(tmp, format!("{{}}\n", std::process::id())).unwrap();
    std::fs::rename(tmp, "{marker}").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(60));
}}
"#,
        marker = marker.display(),
    );
    let pkg = temp_crate(name, &lib_rs);
    let work = pkg.join("work");
    let work_str = work.to_str().unwrap();

    let mut command = tmt_command(
        &pkg,
        &[
            "--no-config",
            "--lib",
            "--checkpoint",
            "--no-effects",
            "--work-dir",
            work_str,
            "--timeout",
            "60",
            "--json",
        ],
    );
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    // Every signal this sends, from its default: SIGHUP, SIGINT, SIGQUIT, SIGTERM.
    with_default_disposition(&mut command, &[1, 2, 3, 15]);
    if let Some((ignored, _)) = ignored {
        use std::os::unix::process::CommandExt as _;
        unsafe extern "C" {
            fn signal(sig: i32, handler: usize) -> usize;
        }
        // SIG_IGN = 1: what `nohup` does for SIGHUP before it runs the command. Hooks
        // run in order, so this comes after the defaults above.
        // SAFETY: `signal` is async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                signal(ignored, 1);
                Ok(())
            })
        };
    }
    let mut child = command.spawn().unwrap();

    let worker_pid = wait_for_pid_file(&marker, Duration::from_secs(45));
    assert!(
        process_alive(worker_pid),
        "expected mutant test worker {worker_pid} to be alive before {signal_name}"
    );

    if let Some((ignored, ignored_name)) = ignored {
        assert_eq!(
            send_signal(child.id(), ignored),
            0,
            "sending {ignored_name} to cargo-tmt"
        );
        // Had the signal been taken for an interrupt, the worker would be stopped and
        // the tool gone well within this second.
        std::thread::sleep(Duration::from_secs(1));
        assert!(
            child.try_wait().unwrap().is_none(),
            "an ignored {ignored_name} must not end the run"
        );
        assert!(
            process_alive(worker_pid),
            "an ignored {ignored_name} must not stop the worker {worker_pid}"
        );
    }

    let signal_sent = Instant::now();
    assert_eq!(
        send_signal(child.id(), signal),
        0,
        "sending {signal_name} to cargo-tmt"
    );

    let output = common::wait_within_limit(child).unwrap();
    let elapsed = signal_sent.elapsed();
    assert_eq!(
        output.status.code(),
        Some(exit_code),
        "expected exit code {exit_code} on {signal_name}, got {:?}; stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    // Only a sanity limit: that a worker which obeys SIGTERM is not waited for the whole
    // grace period is shown by comparison in the SIGINT test above.
    assert!(
        elapsed < Duration::from_secs(30),
        "{signal_name} should stop the run (took {elapsed:?})"
    );
    assert!(
        !process_alive(worker_pid),
        "mutant worker {worker_pid} survived after {signal_name} exit"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("interrupted ({signal_name})")),
        "expected {signal_name} notice in stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("--checkpoint"),
        "expected checkpoint resume hint in stderr:\n{stderr}"
    );

    // Follow-on run must acquire the work directory lock cleanly.
    let follow_on = tmt_command(&pkg, &["--no-config", "--work-dir", work_str, "--list"])
        .output_within_limit()
        .unwrap();
    assert!(
        follow_on.status.success(),
        "follow-on run should acquire work dir after {signal_name}; stderr={}",
        String::from_utf8_lossy(&follow_on.stderr)
    );
}

/// A signal that comes while the finished campaign waits for the lock of its baseline
/// leaves the baseline unwritten, and the report is given all the same.
#[cfg(unix)]
#[test]
fn a_signal_while_the_baseline_waits_for_its_lock_still_gives_the_report() {
    use std::io::BufRead;
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    let path = temp_crate(
        "baseline-lock-signal",
        "pub fn positive(x: i32) -> bool {\n    x > 0\n}\n\n#[test]\nfn one_is_positive() {\n    assert!(positive(1));\n}\n",
    );
    let baselines = path.join("baselines");
    fs::create_dir_all(&baselines).unwrap();
    // Another writer of a baseline in that directory, for the whole run.
    let other = fs::File::open(&baselines).unwrap();
    assert_eq!(unsafe { flock(other.as_raw_fd(), 2 | 4) }, 0); // LOCK_EX | LOCK_NB
    let baseline = baselines.join("baseline.json");

    let mut command = tmt_command(&path, &["--write-baseline"]);
    let mut child = with_default_disposition(&mut command, &[15])
        .arg(&baseline)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The reads below wait for the run: past the limit it is killed and they end.
    let _watchdog = common::Watchdog::start(child.id(), common::PROCESS_LIMIT);
    let stdout = child.stdout.take().unwrap();
    let reading = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut { stdout }, &mut text);
        text
    });
    let mut said = String::new();
    let mut lines = std::io::BufReader::new(child.stderr.take().unwrap()).lines();
    for line in lines.by_ref() {
        let line = line.unwrap();
        said.push_str(&line);
        said.push('\n');
        // All mutants are done: what is left is the baseline, which waits.
        if let Some(count) = line.strip_prefix("tmt: mutants: ")
            && let Some((done, rest)) = count.split_once('/')
            && rest.starts_with(&format!("{done} completed"))
        {
            break;
        }
    }
    // The rest is read too: a closed pipe would end the run otherwise.
    let rest = std::thread::spawn(move || lines.map_while(Result::ok).collect::<Vec<_>>());
    std::thread::sleep(Duration::from_millis(1500));
    assert!(child.try_wait().unwrap().is_none(), "{said}");
    assert_eq!(send_signal(child.id(), 15), 0);
    let status = child.wait().unwrap();
    let report = reading.join().unwrap();
    said.push_str(&rest.join().unwrap().join("\n"));
    assert_eq!(status.code(), Some(143), "{said}\n{report}");
    assert!(report.contains("positive"), "no report: {report}");
    assert!(!baseline.exists());
    drop(other);
}

/// Starts `cargo tmt` with `args` on a crate whose test blocks under a mutant, sends
/// SIGTERM while that test runs, and returns the exit code and stderr. With
/// `close_stdout`, the reading end of stdout is closed first, so that the partial
/// report meets EPIPE (as `cargo tmt | head` does). `config` is written as tmt.toml.
#[cfg(unix)]
fn sigterm_ending(
    name: &str,
    args: &[&str],
    config: Option<&str>,
    close_stdout: bool,
) -> (Option<i32>, String) {
    let marker = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-worker.pid"));
    let _ = fs::remove_file(&marker);
    let lib_rs = format!(
        r#"
pub fn positive(x: i32) -> bool {{
    x > 0
}}

#[test]
fn blocks_under_mutant_only() {{
    if positive(1) {{
        return;
    }}
    let tmp = "{marker}.tmp";
    std::fs::write(tmp, format!("{{}}\n", std::process::id())).unwrap();
    std::fs::rename(tmp, "{marker}").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(60));
}}
"#,
        marker = marker.display(),
    );
    let pkg = temp_crate(name, &lib_rs);
    if let Some(config) = config {
        write(&pkg, "tmt.toml", config);
    }
    let work = pkg.join("work");
    let mut all = vec![
        "--lib",
        "--no-effects",
        "--work-dir",
        work.to_str().unwrap(),
        "--timeout",
        "60",
    ];
    all.extend_from_slice(args);
    let mut command = tmt_command(&pkg, &all);
    command
        .current_dir(&pkg)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    with_default_disposition(&mut command, &[1, 2, 3, 15]);
    let mut child = command.spawn().unwrap();
    if close_stdout {
        drop(child.stdout.take());
    }
    let worker_pid = wait_for_pid_file(&marker, Duration::from_secs(45));
    assert!(process_alive(worker_pid));
    assert_eq!(
        send_signal(child.id(), 15),
        0,
        "sending SIGTERM to cargo-tmt"
    );
    let started = Instant::now();
    let output = common::wait_within_limit(child).unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "SIGTERM should stop the run"
    );
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// An interruption decides the exit code even when the partial report cannot be
/// written: `cargo tmt | head` stopped with Ctrl-C exits with the signal's code, not 1.
#[cfg(unix)]
#[test]
fn an_interrupted_run_whose_report_cannot_be_written_still_exits_with_the_signal_code() {
    for (name, format, written_by) in [
        (
            "sigterm-epipe",
            "--json",
            "tmt: error: failed to write report",
        ),
        ("sigterm-epipe-jsonl", "--format=jsonl", "tmt: error: "),
    ] {
        let (code, stderr) = sigterm_ending(
            name,
            &["--no-config", format, "--emit-todos", "todo.rs"],
            None,
            true,
        );
        assert_eq!(code, Some(143), "{format}: stderr: {stderr}");
        assert!(stderr.contains(written_by), "{format}: stderr: {stderr}");
        assert!(
            stderr.contains("interrupted (SIGTERM)"),
            "{format}: stderr: {stderr}"
        );
        assert!(
            stderr.contains("tmt: the run was interrupted; skipped writing todo.rs"),
            "{format}: stderr: {stderr}"
        );
    }
}

/// A workspace run, with the text report or JSONL, tells how to resume exactly when a
/// member's settings turn the checkpoint on: only a `[package.<name>]` section turning
/// it on gives the hint, and a top-level `checkpoint = true` that the member turns off
/// gives none.
#[cfg(unix)]
#[test]
fn a_workspace_run_gives_the_resume_hint_when_a_member_checkpoint_is_in_use() {
    for (name, format, config, hint) in [
        (
            "ws-text-member-checkpoint",
            "text",
            "[package.ws-text-member-checkpoint]\ncheckpoint = true\n",
            true,
        ),
        (
            "jsonl-member-checkpoint",
            "jsonl",
            "[package.jsonl-member-checkpoint]\ncheckpoint = true\n",
            true,
        ),
        (
            "ws-text-member-no-checkpoint",
            "text",
            "checkpoint = true\n[package.ws-text-member-no-checkpoint]\ncheckpoint = false\n",
            false,
        ),
        (
            "jsonl-member-no-checkpoint",
            "jsonl",
            "checkpoint = true\n[package.jsonl-member-no-checkpoint]\ncheckpoint = false\n",
            false,
        ),
    ] {
        let (code, stderr) = sigterm_ending(
            name,
            &["--workspace", "--format", format],
            Some(config),
            false,
        );
        assert_eq!(code, Some(143), "{name}: stderr: {stderr}");
        assert_eq!(
            stderr.contains("rerun with the same --checkpoint"),
            hint,
            "{name}: stderr: {stderr}"
        );
    }
}

#[test]
fn parallel_baseline_keeps_libtest_threads_for_source_mutants() {
    let pkg = temp_crate("baseline-threads", "pub fn number() -> u32 { 9 }\n");
    write(
        &pkg,
        "tests/observe.rs",
        r#"
#[test]
fn observe() {
    use std::io::Write;
    let threads = std::env::args().find(|s| s.starts_with("--test-threads=")).unwrap();
    let mut file = std::fs::OpenOptions::new().create(true).append(true)
        .open(std::env::var_os("THREAD_RECORD").unwrap()).unwrap();
    writeln!(file, "{threads}").unwrap();
    let _ = baseline_threads::number();
}
"#,
    );
    let record = pkg.join("observed");
    let out = tmt_command(
        &pkg,
        &[
            "--no-config",
            "--source-only",
            "--baseline-jobs",
            "2",
            "--quiet",
        ],
    )
    .env("THREAD_RECORD", &record)
    .output_within_limit()
    .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = fs::read_to_string(record).unwrap();
    assert!(log.lines().count() > 1, "{log}");
    assert!(
        log.lines().all(|line| Some(line) == log.lines().next()),
        "{log}"
    );
}
