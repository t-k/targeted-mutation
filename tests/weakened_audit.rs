mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::fixture_command;
use serde_json::Value;
use targeted_mutation::report::{
    Analysis, Evaluation, Finding, Location, Report, SurvivorBreakdown, WeakenedChecks,
    WeakenedSkipReason, render_markdown, render_markdown_summary, render_text,
};

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn tmt(dir: &Path, args: &[&str]) -> Run {
    let output = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    Run {
        code: output.status.code().unwrap(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn temp_crate(name: &str, lib_rs: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    fs::write(dir.join(".gitignore"), "target/\nCargo.lock\ntmt.toml\n").unwrap();
    fs::write(dir.join("src/lib.rs"), lib_rs).unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["config", "user.name", "Test"]);
    git(&dir, &["config", "user.email", "test@example.com"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "base"]);
    dir
}

#[test]
fn pict_weakened_audit_summary_reconciles_across_all_formats() {
    let tsv = include_str!("data/weakened_audit.pict.tsv");
    let mut lines = tsv.lines().filter(|l| !l.trim().is_empty());
    let header: Vec<&str> = lines.next().expect("header").split('\t').collect();
    assert_eq!(
        header,
        [
            "SourceScope",
            "WeakenedFlag",
            "OldTestState",
            "BeyondTrialState",
            "ReportFormat"
        ]
    );

    let mut rows = 0usize;
    for (row_idx, line) in lines.enumerate() {
        rows += 1;
        let cols: Vec<&str> = line.split('\t').collect();
        let (source_scope, weakened_flag, old_state, trial_state, format) =
            (cols[0], cols[1], cols[2], cols[3], cols[4]);

        let scoped_sites = usize::from(source_scope == "scoped_and_beyond") * 2;
        let scoped_run = scoped_sites * 2;
        let scoped_killed = if scoped_sites > 0 { scoped_run - 1 } else { 0 };
        let scoped_survived = scoped_run - scoped_killed;

        let mut findings = Vec::new();
        let mut weakened = Vec::new();
        if scoped_survived > 0 {
            findings.push(Finding::AssertionGap {
                at: Location {
                    file: "src/lib.rs".into(),
                    line: 5,
                    column: 5,
                    code: "scoped_call()".into(),
                    item: "changed_fn".into(),
                    id: "assertion_gap|src/lib.rs|changed_fn|scoped_call()|0".into(),
                },
                survivors: vec!["delete `scoped_call();`".into()],
                tests: vec!["tests::scoped".into()],
                effects: vec![],
                effects_of: None,
                witness: None,
                likely_equivalent: None,
            });
        }

        let beyond_unable = usize::from(trial_state == "current_unable");
        let (
            beyond_sites,
            beyond_eval,
            beyond_killed,
            beyond_weakened,
            beyond_preexisting,
            beyond_uncompared,
            beyond_pending,
            beyond_not_eval,
            skipped_reason,
            interrupted,
        ) = match weakened_flag {
            "disabled" => (
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                Some(WeakenedSkipReason::Disabled),
                false,
            ),
            "source_only" => (
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                Some(WeakenedSkipReason::SourceOnly),
                false,
            ),
            "enabled" => match old_state {
                "compatible_weakened" => {
                    let at = Location {
                        file: "src/lib.rs".into(),
                        line: 40,
                        column: 8,
                        code: "age >= 18".into(),
                        item: "unchanged_fn".into(),
                        id: "input_gap|src/lib.rs|unchanged_fn|age >= 18|0".into(),
                    };
                    weakened.push(at.clone());
                    findings.push(Finding::InputGap {
                        at,
                        survivors: vec!["`age > 18`".into()],
                        survivor_count: 1,
                        add_tests: vec!["`age` = 18".into()],
                        observed: Some("`age` = 20".into()),
                        tests: vec!["tests::check".into()],
                        verified: true,
                        likely_equivalent: None,
                    });
                    (3, 4, 2, 1, 1, 0, 0, 0, None, false)
                }
                "compatible_preexisting" => (3, 4, 3, 0, 1, 0, 0, 0, None, false),
                "incompatible_build_or_fail" => (
                    3,
                    1,
                    0,
                    0,
                    0,
                    1,
                    0,
                    5,
                    Some(WeakenedSkipReason::IncompatiblePreviousTests),
                    false,
                ),
                "old_baseline_failed_or_timeout" => (
                    3,
                    1,
                    0,
                    0,
                    0,
                    1,
                    0,
                    5,
                    Some(WeakenedSkipReason::PreviousTestsFailed),
                    false,
                ),
                "interrupted_mid_beyond" => (3, 2, 1, 0, 0, 1, 1, 4, None, true),
                "interrupted_mid_comparison" => {
                    let at = Location {
                        file: "src/lib.rs".into(),
                        line: 40,
                        column: 8,
                        code: "age >= 18".into(),
                        item: "unchanged_fn".into(),
                        id: "input_gap|src/lib.rs|unchanged_fn|age >= 18|0".into(),
                    };
                    weakened.push(at.clone());
                    findings.push(Finding::InputGap {
                        at,
                        survivors: vec!["`age > 18`".into()],
                        survivor_count: 1,
                        add_tests: vec!["`age` = 18".into()],
                        observed: Some("`age` = 20".into()),
                        tests: vec!["tests::check".into()],
                        verified: true,
                        likely_equivalent: None,
                    });
                    (3, 4, 1, 1, 1, 1, 1, 0, None, true)
                }
                other => panic!("unexpected OldTestState: {other}"),
            },
            other => panic!("unexpected WeakenedFlag: {other}"),
        };

        let mutants_run = scoped_run + beyond_eval;
        let mutants_killed = scoped_killed + beyond_killed;
        let mutants_survived = mutants_run - mutants_killed;
        let reported_survivors = scoped_survived + beyond_weakened;
        let mutants_not_evaluated = beyond_unable + if interrupted { beyond_not_eval } else { 0 };

        let wc = WeakenedChecks {
            sites: beyond_sites,
            evaluated: beyond_eval,
            killed: beyond_killed,
            weakened: beyond_weakened,
            suppressed: 0,
            incomplete: beyond_unable,
            pending_comparison: beyond_pending,
            not_evaluated: beyond_not_eval,
            skipped_reason,
        };

        let mut report = Report {
            package: "demo".into(),
            sites: scoped_sites + beyond_sites,
            analysis: Analysis {
                since: Some("abc123def4567890".into()),
                no_weakened_tests: weakened_flag == "disabled",
                source_only: weakened_flag == "source_only",
                ..Analysis::default()
            },
            interrupted,
            mutants_not_evaluated,
            mutants_run,
            mutants_killed,
            mutants_survived,
            survivor_breakdown: SurvivorBreakdown {
                reported: reported_survivors,
                preexisting_unchanged: beyond_preexisting,
                unchanged_not_compared: beyond_uncompared,
                ..SurvivorBreakdown::default()
            },
            findings,
            weakened,
            weakened_checks: Some(wc),
            ..Report::default()
        };
        report.record_evaluation();

        assert!(
            report.counts_reconcile(),
            "row {row_idx} ({cols:?}) failed reconciliation: {report:#?}"
        );

        // Pure test-only baseline failure must be marked incomplete evaluation.
        if skipped_reason == Some(WeakenedSkipReason::PreviousTestsFailed) {
            assert!(
                matches!(
                    report.evaluation,
                    Some(Evaluation::Partial | Evaluation::NoMutantsExecuted)
                ),
                "row {row_idx} ({cols:?}) expected incomplete evaluation: {:?}",
                report.evaluation
            );
        }
        // Explicitly disabling `--no-weakened-tests` on clean scoped changes must not mark Partial.
        if weakened_flag == "disabled" && beyond_unable == 0 && !interrupted {
            assert_ne!(
                report.evaluation,
                Some(Evaluation::Partial),
                "row {row_idx} ({cols:?}) unexpectedly partial"
            );
        }

        match format {
            "json" | "jsonl" => {
                let json: Value = if format == "json" {
                    let s = serde_json::to_string_pretty(&report).unwrap();
                    serde_json::from_str(&s).unwrap()
                } else {
                    let s = serde_json::to_string(&report).unwrap();
                    assert!(!s.contains('\n'));
                    serde_json::from_str(&s).unwrap()
                };
                assert_eq!(json["weakened_checks"]["evaluated"], beyond_eval);
                assert_eq!(json["weakened_checks"]["weakened"], beyond_weakened);
                if let Some(reason) = skipped_reason {
                    let expected_str = match reason {
                        WeakenedSkipReason::Disabled => "disabled",
                        WeakenedSkipReason::SourceOnly => "source_only",
                        WeakenedSkipReason::IncompatiblePreviousTests => {
                            "incompatible_previous_tests"
                        }
                        WeakenedSkipReason::PreviousTestsFailed => "previous_tests_failed",
                        WeakenedSkipReason::PreviousTestsTimedOut => "previous_tests_timed_out",
                        WeakenedSkipReason::PreviousTestsUnable => "previous_tests_unable",
                    };
                    assert_eq!(
                        json["weakened_checks"]["skipped_reason"], expected_str,
                        "row {row_idx}: {json:#}"
                    );
                } else {
                    assert!(json["weakened_checks"]["skipped_reason"].is_null());
                }
            }
            "text" => {
                let text = render_text(&report, false);
                assert!(
                    text.contains("weakened-test checks:"),
                    "row {row_idx} text missing weakened-test checks summary:\n{text}"
                );
                if skipped_reason.is_some() {
                    assert!(
                        text.contains("skipped") || text.contains("incomplete"),
                        "row {row_idx} text missing skip/incomplete visibility:\n{text}"
                    );
                } else {
                    assert!(
                        text.contains("scoped changes:"),
                        "row {row_idx} text missing scoped breakdown:\n{text}"
                    );
                }
            }
            "markdown" | "markdown_summary" => {
                let md = if format == "markdown" {
                    render_markdown(&report, false)
                } else {
                    render_markdown_summary(&report, false)
                };
                assert!(
                    md.contains("**Weakened-test checks**:"),
                    "row {row_idx} markdown missing Weakened-test checks:\n{md}"
                );
                if skipped_reason.is_some() {
                    assert!(
                        md.contains("skipped") || md.contains("incomplete"),
                        "row {row_idx} markdown missing skip/incomplete visibility:\n{md}"
                    );
                } else {
                    assert!(
                        md.contains("**Scoped changes**:"),
                        "row {row_idx} markdown missing Scoped changes:\n{md}"
                    );
                }
            }
            other => panic!("unexpected ReportFormat: {other}"),
        }
    }
    assert_eq!(rows, 39);
}

#[test]
fn no_weakened_tests_flag_config_source_only_and_constants_boundaries() {
    let base_src = r#"pub fn unchanged_age(age: u32) -> bool {
    age >= 18
}

pub fn unchanged_preexisting(x: i32) -> bool {
    x > 0
}

pub fn combined(flag: bool, x: i32) -> bool {
    flag && x > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_all() {
        assert!(unchanged_age(18));
        assert!(unchanged_age(20));
        assert!(!unchanged_age(17));
        let _ = unchanged_preexisting(5);
        assert!(combined(true, 5));
        assert!(!combined(false, 5));
    }
}
"#;
    let dir = temp_crate("weakened-slice2", base_src);
    let base = git(&dir, &["rev-parse", "HEAD"]);

    // 1. Weaken the test for `unchanged_age(18)` AND touch `combined` line (`flag` -> `flag`),
    //    leaving `x > 0` in `combined` constantly true (`x = 5`) on both old and new tests.
    let edited = base_src
        .replace("        assert!(unchanged_age(18));\n", "")
        .replace("    flag && x > 0", "    (flag) && x > 0");
    fs::write(dir.join("src/lib.rs"), &edited).unwrap();

    // (a) `--no-weakened-tests` skips `unchanged_age` (line 2), reports `analysis.no_weakened_tests`,
    //     records `weakened_checks.skipped_reason == "disabled"`, AND still reports the scoped
    //     `RhsNeverDecides` gap on `(flag) && x > 0`!
    let disabled_run = tmt(
        &dir,
        &[
            "--since",
            &base,
            "--no-weakened-tests",
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(
        disabled_run.code, 2,
        "stdout={}\nstderr={}",
        disabled_run.stdout, disabled_run.stderr
    );
    let disabled_json: Value = serde_json::from_str(&disabled_run.stdout).unwrap();
    assert_eq!(disabled_json["analysis"]["no_weakened_tests"], true);
    assert_eq!(
        disabled_json["weakened_checks"]["skipped_reason"],
        "disabled"
    );
    let disabled_lines: Vec<u64> = disabled_json["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["line"].as_u64().unwrap())
        .collect();
    assert_eq!(
        disabled_lines,
        [10],
        "expected only scoped line 10, not unchanged line 2: {disabled_json:#}"
    );

    // (b) `tmt.toml` `weakened_tests = false` has the same effect without CLI flag.
    fs::write(dir.join("tmt.toml"), "weakened_tests = false\n").unwrap();
    let cfg_run = tmt(&dir, &["--since", &base, "--json", "--quiet", "--no-effects"]);
    assert_eq!(cfg_run.code, 2, "{}\n{}", cfg_run.stdout, cfg_run.stderr);
    let cfg_json: Value = serde_json::from_str(&cfg_run.stdout).unwrap();
    assert_eq!(cfg_json["analysis"]["no_weakened_tests"], true);
    assert_eq!(cfg_json["weakened_checks"]["skipped_reason"], "disabled");
    fs::remove_file(dir.join("tmt.toml")).unwrap();

    // (c) `--source-only` must NOT leak unchanged `beyond` sites (`unchanged_age` / `unchanged_preexisting`)
    //     into per-site source rebuilds, and must record `skipped_reason: "source_only"`.
    let src_only_run = tmt(
        &dir,
        &["--since", &base, "--source-only", "--json", "--quiet"],
    );
    let src_only_json: Value = serde_json::from_str(&src_only_run.stdout).unwrap();
    assert_eq!(
        src_only_json["weakened_checks"]["skipped_reason"],
        "source_only"
    );
    let src_only_lines: Vec<u64> = src_only_json["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["line"].as_u64().unwrap())
        .collect();
    assert!(
        src_only_lines.iter().all(|&l| l == 9 || l == 10),
        "unchanged lines leaked into --source-only findings: {src_only_json:#}"
    );

    // (d) Default `--since` (weakened enabled) catches BOTH weakened `unchanged_age` (line 2)
    //     AND scoped `(flag) && x > 0` (line 10) even if `x > 0` was an unemitted preexisting
    //     constant expression on an unchanged line!
    let multi_line_src = r#"pub fn unchanged_age(age: u32) -> bool {
    age >= 18
}

pub fn combined(flag: bool, x: i32) -> bool {
    flag
        && x > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_all() {
        assert!(unchanged_age(18));
        assert!(unchanged_age(20));
        assert!(!unchanged_age(17));
        assert!(combined(true, 5));
        assert!(!combined(false, 5));
    }
}
"#;
    fs::write(dir.join("src/lib.rs"), multi_line_src).unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "multiline"]);
    let ml_base = git(&dir, &["rev-parse", "HEAD"]);
    // Touch ONLY line 6 (`flag` -> `(flag)`), leaving line 7 (`&& x > 0`) UNCHANGED (`beyond`!),
    // while weakening `unchanged_age(18)`.
    let ml_edited = multi_line_src
        .replace("        assert!(unchanged_age(18));\n", "")
        .replace("    flag\n", "    (flag)\n");
    fs::write(dir.join("src/lib.rs"), &ml_edited).unwrap();
    let ml_run = tmt(
        &dir,
        &["--since", &ml_base, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(ml_run.code, 2, "{}\n{}", ml_run.stdout, ml_run.stderr);
    let ml_json: Value = serde_json::from_str(&ml_run.stdout).unwrap();
    let ml_codes: Vec<&str> = ml_json["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["code"].as_str().unwrap())
        .collect();
    assert_eq!(
        ml_codes,
        ["age >= 18", "(flag) && x > 0"],
        "expected both weakened `age >= 18` and scoped `(flag) && x > 0` (must not be suppressed by unemitted beyond constant `x > 0`): {ml_json:#}"
    );
}
