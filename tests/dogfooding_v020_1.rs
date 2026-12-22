//! Integration and PICT-driven tests for v0.20.1 cross-language dogfooding follow-ups:
//! - Incremental per-mutant `--checkpoint` persistence on SIGTERM and resume in `--source-only`
//! - Non-empty partial JSON with `"interrupted": true` on SIGTERM in `--source-only` and `--workspace`
//! - Early/mid workspace interruption SARIF & JSON schema consistency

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

fn temp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("dogfood-v020-1-{name}"));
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
fn pict_dogfooding_v020_1_interrupt_and_checkpoint_matrix() {
    let table = include_str!("data/dogfooding_v020_1.pict.tsv");
    let mut rows = 0usize;
    for (idx, line) in table.lines().enumerate().skip(1) {
        if line.trim().is_empty() {
            continue;
        }
        rows += 1;
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 4, "row {idx}: {line}");
        let (phase, format, _checkpoint, _signal) = (cols[0], cols[1], cols[2], cols[3]);

        match phase {
            "WorkspaceEarly" => match format {
                "Sarif" => {
                    let sarif_str =
                        report::workspace_sarif_interrupted(&[], &[], &[], true).to_string();
                    let sarif: Value = serde_json::from_str(&sarif_str).unwrap();
                    assert_eq!(sarif["runs"].as_array().unwrap().len(), 1);
                    assert_eq!(
                        sarif["runs"][0]["invocations"][0]["executionSuccessful"],
                        Value::Bool(false)
                    );
                    assert_eq!(
                        sarif["runs"][0]["properties"]["interrupted"],
                        Value::Bool(true)
                    );
                }
                "Json" | "Jsonl" | "Text" => {
                    let stub = Report {
                        package: "pkg".into(),
                        interrupted: true,
                        evaluation: Some(Evaluation::NoMutantsExecuted),
                        ..Report::default()
                    };
                    assert!(stub.counts_reconcile());
                    let json: Value = serde_json::to_value(&stub).unwrap();
                    assert_eq!(json["interrupted"], Value::Bool(true));
                }
                other => panic!("unexpected Format: {other}"),
            },
            "WorkspaceMid" => {
                let done = Report {
                    package: "pkg_a".into(),
                    sites: 1,
                    mutants_run: 2,
                    mutants_killed: 2,
                    ..Report::default()
                };
                let partial = Report {
                    package: "pkg_b".into(),
                    interrupted: true,
                    sites: 2,
                    mutants_run: 1,
                    mutants_killed: 1,
                    mutants_not_evaluated: 3,
                    evaluation: Some(Evaluation::Partial),
                    ..Report::default()
                };
                assert!(done.counts_reconcile());
                assert!(partial.counts_reconcile());
                if format == "Sarif" {
                    let sarif_str =
                        report::workspace_sarif_interrupted(&[done, partial], &[], &[], true)
                            .to_string();
                    let sarif: Value = serde_json::from_str(&sarif_str).unwrap();
                    assert_eq!(sarif["runs"].as_array().unwrap().len(), 2);
                    assert_eq!(
                        sarif["runs"][0]["invocations"][0]["executionSuccessful"],
                        Value::Bool(true)
                    );
                    assert_eq!(
                        sarif["runs"][1]["invocations"][0]["executionSuccessful"],
                        Value::Bool(false)
                    );
                    assert_eq!(
                        sarif["runs"][1]["properties"]["interrupted"],
                        Value::Bool(true)
                    );
                }
            }
            "WitnessEval" | "WitnessDistinguish" | "AuditRerun" | "SourceOnly" => {
                let rep = Report {
                    package: "pkg".into(),
                    interrupted: true,
                    sites: 2,
                    mutants_run: 2,
                    mutants_killed: 2,
                    mutants_survived: 0,
                    mutants_not_evaluated: 2,
                    evaluation: Some(Evaluation::Partial),
                    ..Report::default()
                };
                assert!(rep.counts_reconcile());
                match format {
                    "Json" | "Jsonl" => {
                        let json: Value = serde_json::to_value(&rep).unwrap();
                        assert_eq!(json["interrupted"], Value::Bool(true));
                        assert_eq!(json["evaluation"], "partial");
                    }
                    "Text" => {
                        let text = report::render_text(&rep, false);
                        assert!(text.contains("interrupted"));
                    }
                    "Sarif" => {
                        let sarif: Value =
                            serde_json::from_str(&report::render_sarif(&rep)).unwrap();
                        assert_eq!(
                            sarif["runs"][0]["properties"]["interrupted"],
                            Value::Bool(true)
                        );
                    }
                    other => panic!("unexpected Format: {other}"),
                }
            }
            other => panic!("unexpected Phase: {other}"),
        }
    }
    assert!(rows >= 24, "expected at least 24 PICT rows, got {rows}");

    // Non-interrupted empty workspace SARIF must keep empty runs array.
    let empty_ok: Value = serde_json::from_str(
        &report::workspace_sarif_interrupted(&[], &[], &[], false).to_string(),
    )
    .unwrap();
    assert!(empty_ok["runs"].as_array().unwrap().is_empty());

    // Workspace interrupted between members (only completed members in `reports`):
    // must keep completed member's executionSuccessful=true AND append an interrupted run.
    let done_only = Report {
        package: "pkg_a".into(),
        sites: 1,
        mutants_run: 2,
        mutants_killed: 2,
        ..Report::default()
    };
    let between_members: Value = serde_json::from_str(
        &report::workspace_sarif_interrupted(&[done_only], &[], &[], true).to_string(),
    )
    .unwrap();
    let runs = between_members["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(
        runs[0]["invocations"][0]["executionSuccessful"],
        Value::Bool(true)
    );
    assert_eq!(
        runs[1]["invocations"][0]["executionSuccessful"],
        Value::Bool(false)
    );
    assert_eq!(runs[1]["properties"]["interrupted"], Value::Bool(true));

    // Interrupted audit trace rerun must not claim tests did the same.
    let audit_incomplete = Report {
        package: "pkg".into(),
        interrupted: true,
        sites: 1,
        mutants_run: 1,
        mutants_killed: 1,
        audit: Some(report::Audit {
            sampled: 1,
            survivors: 1,
            trace_rerun_incomplete: true,
            ..report::Audit::default()
        }),
        evaluation: Some(Evaluation::Partial),
        ..Report::default()
    };
    let audit_text = report::render_text(&audit_incomplete, false);
    assert!(
        audit_text.contains("trace rerun interrupted before completion"),
        "expected incomplete trace rerun note; got:\n{audit_text}"
    );
    assert!(
        !audit_text.contains("recorded once more, the tests did the same"),
        "must not claim identical trace rerun when interrupted; got:\n{audit_text}"
    );
    let audit_json: Value = serde_json::to_value(&audit_incomplete).unwrap();
    assert_eq!(
        audit_json["audit"]["trace_rerun_incomplete"],
        Value::Bool(true)
    );
    let audit_complete = report::Audit::default();
    let audit_complete_json: Value = serde_json::to_value(&audit_complete).unwrap();
    assert!(audit_complete_json.get("trace_rerun_incomplete").is_none());
}

#[cfg(unix)]
#[test]
fn source_only_sigterm_flushes_checkpoint_incrementally_and_emits_partial_json_then_resumes() {
    let root = temp_dir("source-only-sigterm-ckpt");
    let dir = root.join("crate");
    let marker = root.join("worker.pid");
    let resume_gate = root.join("resume.ok");
    let work = root.join("work");
    let lib_rs = format!(
        r#"
pub fn first_check(x: i32) -> bool {{
    x > 0
}}

pub fn second_check(x: i32) -> bool {{
    x > 10
}}

#[test]
fn test_first() {{
    assert!(first_check(1));
    assert!(!first_check(0));
}}

#[test]
fn test_second() {{
    if second_check(11) && !second_check(10) {{
        return;
    }}
    if !std::path::Path::new("{resume_gate}").exists() {{
        let tmp = "{marker}.tmp";
        std::fs::write(tmp, format!("{{}}\n", std::process::id())).unwrap();
        std::fs::rename(tmp, "{marker}").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(60));
    }}
    panic!("second_check mutated");
}}
"#,
        marker = marker.display(),
        resume_gate = resume_gate.display(),
    );
    write_crate(&dir, "source_only_ckpt", &lib_rs);

    let child = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&dir)
        .args([
            "--no-config",
            "--source-only",
            "--checkpoint",
            "--format",
            "json",
            "--work-dir",
            work.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let _worker_pid = wait_for_pid_file(&marker, Duration::from_secs(90));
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
        "stdout JSON must not be empty on SIGTERM in --source-only; stderr:\n{stderr}"
    );
    let json: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("invalid JSON on SIGTERM: {e}\nstdout:\n{stdout}\nstderr:\n{stderr}")
    });
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["package"], "source_only_ckpt");
    assert_eq!(json["interrupted"], Value::Bool(true));
    assert!(
        json["mutants_run"].as_u64().unwrap() >= 1,
        "expected at least 1 completed mutant before SIGTERM: {json}"
    );
    assert!(
        json["mutants_not_evaluated"].as_u64().unwrap() >= 1,
        "expected at least 1 unevaluated mutant after SIGTERM: {json}"
    );

    // Checkpoint must already have incrementally persisted completed outcomes before SIGTERM.
    let ckpt_path = work.join("checkpoint.jsonl");
    let ckpt_text = fs::read_to_string(&ckpt_path).expect("checkpoint.jsonl should exist");
    let outcome_count = ckpt_text
        .lines()
        .filter(|line| line.contains("\"event\":\"outcome\""))
        .count();
    assert!(
        outcome_count >= 1,
        "expected incremental checkpoint outcomes before interruption; checkpoint.jsonl:\n{ckpt_text}"
    );
    assert!(
        !ckpt_text.contains("\"event\":\"campaign_completed\""),
        "interrupted run must not mark campaign_completed; checkpoint.jsonl:\n{ckpt_text}"
    );

    // Now allow the second mutant to complete immediately and resume from checkpoint.
    fs::write(&resume_gate, "go\n").unwrap();
    let resume_out = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&dir)
        .args([
            "--no-config",
            "--source-only",
            "--checkpoint",
            "--format",
            "json",
            "--work-dir",
            work.to_str().unwrap(),
        ])
        .output_within_limit()
        .unwrap();
    let resume_code = resume_out.status.code().unwrap();
    let resume_stdout = String::from_utf8(resume_out.stdout).unwrap();
    let resume_stderr = String::from_utf8(resume_out.stderr).unwrap();
    assert_eq!(
        resume_code, 0,
        "resumed run should kill all mutants cleanly; stderr:\n{resume_stderr}"
    );
    let resume_json: Value = serde_json::from_str(&resume_stdout).unwrap();
    assert!(resume_json.get("interrupted").is_none());
    assert_eq!(resume_json["mutants_not_evaluated"], 0);

    let ckpt_after = fs::read_to_string(&ckpt_path).unwrap();
    let resumed_source: Option<Value> = ckpt_after
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|ev| ev["event"] == "phase_resumed" && ev["phase"] == "source");
    let resumed_source = resumed_source.unwrap_or_else(|| {
        panic!(
            "resumed run should emit phase_resumed for source phase; checkpoint.jsonl:\n{ckpt_after}"
        )
    });
    assert_eq!(
        resumed_source["reused"].as_u64(),
        Some(outcome_count as u64),
        "expected all previously persisted outcomes to be reused: {resumed_source}"
    );
    assert!(
        resumed_source["pending"].as_u64().unwrap() >= 1,
        "expected at least 1 pending candidate on resume: {resumed_source}"
    );
    assert!(
        ckpt_after.contains("\"event\":\"campaign_completed\""),
        "completed run should mark campaign_completed; checkpoint.jsonl:\n{ckpt_after}"
    );
}

#[cfg(unix)]
#[test]
fn workspace_sigterm_emits_valid_json_with_top_level_interrupted_flag() {
    let dir = temp_dir("workspace-sigterm-json");
    let marker = dir.join("worker.pid");
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"pkg_a\", \"pkg_b\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::create_dir_all(dir.join("pkg_a/src")).unwrap();
    fs::write(
        dir.join("pkg_a/Cargo.toml"),
        "[package]\nname = \"pkg_a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("pkg_a/src/lib.rs"),
        "pub fn ok(x: i32) -> bool { x > 0 }\n#[test] fn t() { assert!(ok(1)); assert!(!ok(0)); }\n",
    )
    .unwrap();

    fs::create_dir_all(dir.join("pkg_b/src")).unwrap();
    fs::write(
        dir.join("pkg_b/Cargo.toml"),
        "[package]\nname = \"pkg_b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    let pkg_b_lib = format!(
        r#"
pub fn slow_check(x: i32) -> bool {{
    x > 10
}}

#[test]
fn slow_test() {{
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
    fs::write(dir.join("pkg_b/src/lib.rs"), pkg_b_lib).unwrap();
    let work = dir.join("work");

    let child = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&dir)
        .args([
            "--workspace",
            "--no-config",
            "--no-effects",
            "--format",
            "json",
            "--work-dir",
            work.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let _worker_pid = wait_for_pid_file(&marker, Duration::from_secs(90));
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
        "workspace stdout JSON must not be empty on SIGTERM; stderr:\n{stderr}"
    );
    let json: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("invalid workspace JSON on SIGTERM: {e}\nstdout:\n{stdout}\nstderr:\n{stderr}")
    });
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["interrupted"], Value::Bool(true));
    let packages = json["packages"].as_array().unwrap();
    assert_eq!(
        packages.len(),
        2,
        "expected completed pkg_a and partial pkg_b: {json}"
    );
    assert_eq!(packages[0]["package"], "pkg_a");
    assert!(packages[0].get("interrupted").is_none());
    assert_eq!(packages[1]["package"], "pkg_b");
    assert_eq!(packages[1]["interrupted"], Value::Bool(true));
}
