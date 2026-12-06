//! Integration and PICT-driven tests for v0.20.0 cross-language dogfooding fixes:
//! - Partial report emission (`"interrupted": true`) on SIGINT/SIGTERM without overwriting `--write-baseline`
//! - Over-broad `// tmt:ignore` warnings when covering killed mutations (including other columns)
//! - Config-file non-applicable key resilience (`format = "sarif"` with `--list`, `source_only = true` with `--no-verify`)
//! - Baseline failure structured JSON coverage

mod common;

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Stdio;
#[cfg(unix)]
use std::time::{Duration, Instant};

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;
use targeted_mutation::report::{self, Evaluation, Report};

fn tmt(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let output = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(dir)
        .args(args)
        .output_within_limit()
        .unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("dogfood-v020-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_crate(dir: &Path, name: &str, lib_rs: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n"
        ),
    )
    .unwrap();
    fs::write(dir.join("src/lib.rs"), lib_rs).unwrap();
}

#[cfg(unix)]
fn send_signal(pid: u32, sig: i32) -> i32 {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe { kill(pid as i32, sig) }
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

#[test]
fn pict_dogfooding_v020_interrupt_report_matrix() {
    let table = include_str!("data/dogfooding_v020.pict.tsv");
    let mut rows = 0usize;
    for (idx, line) in table.lines().enumerate().skip(1) {
        if line.trim().is_empty() {
            continue;
        }
        rows += 1;
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 5, "row {idx}: {line}");
        let (stage, format, _signal, _write_baseline, workspace) =
            (cols[0], cols[1], cols[2], cols[3], cols[4]);

        let mut rep = Report {
            package: "pkg".into(),
            interrupted: true,
            ..Report::default()
        };
        if stage == "BeforeMutants" {
            rep.sites = 0;
            rep.mutants_run = 0;
            rep.mutants_not_evaluated = 0;
            rep.evaluation = Some(Evaluation::NoMutantsExecuted);
        } else {
            rep.sites = 3;
            rep.mutants_run = 2;
            rep.mutants_killed = 2;
            rep.mutants_survived = 0;
            rep.mutants_not_evaluated = 4;
            rep.evaluation = Some(Evaluation::Partial);
        }
        assert!(rep.counts_reconcile());

        match format {
            "Json" | "Jsonl" => {
                let json: Value = serde_json::to_value(&rep).unwrap();
                assert_eq!(json["interrupted"], Value::Bool(true));
                assert_eq!(
                    json["mutants_not_evaluated"],
                    Value::from(rep.mutants_not_evaluated)
                );
                if stage == "BeforeMutants" {
                    assert_eq!(json["evaluation"], "no_mutants_executed");
                } else {
                    assert_eq!(json["evaluation"], "partial");
                }
            }
            "Text" => {
                let text = report::render_text(&rep, false);
                assert!(
                    text.contains("interrupted"),
                    "row {idx}: text output should note interruption: {text}"
                );
            }
            "Sarif" => {
                if workspace == "Multi" {
                    let sarif_str = report::workspace_sarif(&[rep], &[]).to_string();
                    let sarif: Value = serde_json::from_str(&sarif_str).unwrap();
                    assert_eq!(
                        sarif["runs"][0]["invocations"][0]["executionSuccessful"],
                        Value::Bool(false)
                    );
                    assert_eq!(
                        sarif["runs"][0]["properties"]["interrupted"],
                        Value::Bool(true)
                    );
                } else {
                    let sarif: Value = serde_json::from_str(&report::render_sarif(&rep)).unwrap();
                    assert_eq!(
                        sarif["runs"][0]["properties"]["interrupted"],
                        Value::Bool(true)
                    );
                }
            }
            other => panic!("unexpected Format: {other}"),
        }
    }
    assert!(rows >= 16, "expected at least 16 PICT rows, got {rows}");

    // Non-interrupted report must omit `interrupted` key for schema compatibility.
    let normal = Report::default();
    let normal_json: Value = serde_json::to_value(&normal).unwrap();
    assert!(normal_json.get("interrupted").is_none());
}

#[cfg(unix)]
#[test]
fn sigterm_emits_partial_json_and_skips_write_baseline() {
    let dir = temp_dir("sigterm-partial-json");
    let marker = dir.join("worker.pid");
    let baseline_out = dir.join("baseline.json");
    let lib_rs = format!(
        r#"
pub fn fast_check(x: i32) -> bool {{
    x > 0
}}

pub fn slow_check(x: i32) -> bool {{
    x > 10
}}

#[test]
fn fast_test() {{
    assert!(fast_check(1));
    assert!(!fast_check(0));
}}

#[test]
fn slow_test_under_mutant() {{
    if slow_check(11) && !slow_check(10) {{
        return;
    }}
    let tmp = "{marker}.tmp";
    std::fs::write(tmp, format!("{{}}\n", std::process::id())).unwrap();
    std::fs::rename(tmp, "{marker}").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(60));
}}
"#,
        marker = marker.display()
    );
    write_crate(&dir, "sigterm_partial", &lib_rs);
    let work = dir.join("work");

    let child = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&dir)
        .args([
            "--no-config",
            "--no-effects",
            "--format",
            "json",
            "--work-dir",
            work.to_str().unwrap(),
            "--write-baseline",
            baseline_out.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let _worker_pid = wait_for_pid_file(&marker, Duration::from_secs(60));
    // Send SIGTERM (15) to cargo-tmt.
    assert_eq!(send_signal(child.id(), 15), 0);

    let output = common::wait_within_limit(child).unwrap();
    let code = output.status.code().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();

    assert_eq!(
        code, 143,
        "expected SIGTERM exit code 143; stderr:\n{stderr}"
    );
    assert!(
        !stdout.trim().is_empty(),
        "stdout JSON must not be empty on SIGTERM; stderr:\n{stderr}"
    );
    let json: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("invalid JSON on SIGTERM: {e}\nstdout:\n{stdout}\nstderr:\n{stderr}")
    });
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["package"], "sigterm_partial");
    assert_eq!(json["interrupted"], Value::Bool(true));
    assert!(
        json["mutants_not_evaluated"].as_u64().unwrap() >= 1,
        "expected at least 1 unevaluated mutant: {json}"
    );
    assert!(
        !baseline_out.exists(),
        "--write-baseline must not be written when interrupted"
    );
}

#[test]
fn tmt_ignore_warns_about_killed_mutations_at_other_columns_and_unused_count() {
    let dir = temp_dir("ignore-killed-warning");
    // Line 2 has two independent comparisons on the same line:
    // - `a > 0`: tested at 1 and 0 (all mutants killed)
    // - `b > 0`: only tested at b=5 (has surviving boundary/input gap)
    // An unscoped `// tmt:ignore` suppresses `b > 0`'s finding while also covering
    // the killed mutations on `a > 0` at another column.
    // Line 6 has only killed mutations, so `// tmt:ignore` matches no findings and
    // should report the covered killed mutation count.
    let lib_rs = r#"pub fn both(a: i32, b: i32) -> bool {
    // tmt:ignore broad ignore covers killed comparison on the left
    a > 0 && b > 0
}

pub fn all_killed(x: i32) -> bool {
    // tmt:ignore stale ignore on fully tested line
    x > 0
}

#[test]
fn tests() {
    assert!(both(1, 5));
    assert!(!both(0, 5));
    assert!(!both(1, -5));
    assert!(all_killed(1));
    assert!(!all_killed(0));
}
"#;
    write_crate(&dir, "ignore_killed", lib_rs);

    let (code, _stdout, stderr) = tmt(&dir, &["--no-config", "--no-effects", "--format", "json"]);
    assert_eq!(code, 0, "all findings are suppressed; stderr:\n{stderr}");
    assert!(
        stderr.contains("also covers") && stderr.contains("killed mutation(s) at other column(s)"),
        "expected broad-ignore killed-column warning; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("matched no findings on an evaluated line (covers")
            && stderr.contains("killed mutation(s)"),
        "expected unused-ignore warning to include killed mutation count; stderr:\n{stderr}"
    );
}

#[test]
fn config_format_sarif_with_list_falls_back_to_text_with_warning() {
    let dir = temp_dir("config-sarif-list");
    write_crate(&dir, "cfg_sarif", "pub fn f(x: i32) -> bool { x > 0 }\n");
    fs::write(dir.join("tmt.toml"), "format = \"sarif\"\n").unwrap();

    // Config-sourced `format = "sarif"` + CLI `--list` should warn and succeed with text output.
    let (code, stdout, stderr) = tmt(&dir, &["--list"]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert!(
        stderr.contains("ignoring config `format = \"sarif\"` for `--list`"),
        "expected fallback warning; stderr:\n{stderr}"
    );
    assert!(
        stdout.contains("src/lib.rs"),
        "expected text candidate listing; stdout:\n{stdout}"
    );

    // Explicit CLI `--list --format sarif` must still fail with exit code 1.
    let (code_cli, _stdout_cli, stderr_cli) = tmt(&dir, &["--list", "--format", "sarif"]);
    assert_eq!(code_cli, 1, "explicit CLI conflict must still fail");
    assert!(
        stderr_cli.contains("--list") && stderr_cli.contains("sarif"),
        "stderr:\n{stderr_cli}"
    );
}

#[test]
fn config_source_only_overridden_by_cli_no_verify() {
    let dir = temp_dir("config-source-only-no-verify");
    write_crate(
        &dir,
        "cfg_so",
        r#"pub fn f(x: i32) -> bool { x > 0 }
#[test]
fn t() { assert!(f(1)); assert!(!f(0)); }
"#,
    );
    fs::write(
        dir.join("tmt.toml"),
        "source_only = true\nliteral_operators = true\n",
    )
    .unwrap();

    // Passing CLI `--no-verify` should override config `source_only = true` cleanly instead of failing.
    let (code, stdout, stderr) = tmt(&dir, &["--no-verify", "--no-effects", "--format", "json"]);
    assert_eq!(code, 0, "stderr:\n{stderr}\nstdout:\n{stdout}");
    let json: Value = serde_json::from_str(&stdout).unwrap();
    assert_ne!(json["analysis"]["source_only"], Value::Bool(true));
    assert_eq!(json["analysis"]["verified"], Value::Bool(false));
}

#[test]
fn tmt_ignore_narrowed_by_column_does_not_warn_about_other_column_killed() {
    let dir = temp_dir("ignore-narrowed-column");
    // `b > 0` starts at column 14 (`    a > 0 && b > 0`).
    // Narrowing with `@14` suppresses only `b > 0` and must not warn about `a > 0` being killed.
    let lib_rs = r#"pub fn both(a: i32, b: i32) -> bool {
    // tmt:ignore[@14] only suppress b > 0
    a > 0 && b > 0
}

#[test]
fn tests() {
    assert!(both(1, 5));
    assert!(!both(0, 5));
    assert!(!both(1, -5));
}
"#;
    write_crate(&dir, "ignore_narrowed", lib_rs);

    let (code, _stdout, stderr) = tmt(&dir, &["--no-config", "--no-effects", "--format", "json"]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert!(
        !stderr.contains("also covers"),
        "narrowed @COL ignore must not warn about other columns; stderr:\n{stderr}"
    );
}

#[test]
fn tmt_ignore_kind_mismatch_at_other_column_does_not_false_warn() {
    let dir = temp_dir("ignore-kind-mismatch");
    // In `--source-only` mode, killed mutants would have produced `survivor` findings,
    // never `input_gap`. A directive `[survivor@14, input_gap@5]` suppresses column 14
    // and cannot suppress `survivor` at column 5, so it must not emit a false "also covers" warning.
    let lib_rs = r#"pub fn both(a: i32, b: i32) -> bool {
    // tmt:ignore[survivor@14, input_gap@5] kind mismatch on col 5
    a > 0 && b > 0
}

#[test]
fn tests() {
    assert!(both(1, 5));
    assert!(!both(0, 5));
    assert!(!both(1, -5));
}
"#;
    write_crate(&dir, "ignore_kind_mismatch", lib_rs);

    let (code, _stdout, stderr) = tmt(&dir, &["--no-config", "--source-only", "--format", "json"]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert!(
        !stderr.contains("also covers"),
        "non-matching kind selector at other column must not false-warn; stderr:\n{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn sigint_during_source_only_emits_partial_json() {
    let dir = temp_dir("sigint-source-only");
    let marker = dir.join("worker.pid");
    let lib_rs = format!(
        r#"
pub fn fast_check(x: i32) -> bool {{
    x > 0
}}

pub fn slow_check(x: i32) -> bool {{
    x > 10
}}

#[test]
fn fast_test() {{
    assert!(fast_check(1));
    assert!(!fast_check(0));
}}

#[test]
fn slow_test_under_mutant() {{
    if slow_check(11) && !slow_check(10) {{
        return;
    }}
    let tmp = "{marker}.tmp";
    std::fs::write(tmp, format!("{{}}\n", std::process::id())).unwrap();
    std::fs::rename(tmp, "{marker}").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(60));
}}
"#,
        marker = marker.display()
    );
    write_crate(&dir, "sigint_so", &lib_rs);
    let work = dir.join("work");

    let child = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&dir)
        .args([
            "--no-config",
            "--source-only",
            "--format",
            "json",
            "--work-dir",
            work.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let _worker_pid = wait_for_pid_file(&marker, Duration::from_secs(60));
    // Send SIGINT (2) to cargo-tmt.
    assert_eq!(send_signal(child.id(), 2), 0);

    let output = common::wait_within_limit(child).unwrap();
    let code = output.status.code().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();

    assert_eq!(
        code, 130,
        "expected SIGINT exit code 130; stderr:\n{stderr}"
    );
    let json: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("invalid JSON on SIGINT: {e}\nstdout:\n{stdout}\nstderr:\n{stderr}")
    });
    assert_eq!(json["interrupted"], Value::Bool(true));
    assert!(
        json["mutants_not_evaluated"].as_u64().unwrap() >= 1,
        "expected at least 1 unevaluated mutant: {json}"
    );
}
