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
    let cfg_run = tmt(
        &dir,
        &["--since", &base, "--json", "--quiet", "--no-effects"],
    );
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

#[test]
fn lazy_precheck_skips_remaining_beyond_mutants_on_incompatible_old_tests_and_reports_reason() {
    // Many unchanged functions so `beyond` plans >= 12 mutants, plus one helper removed.
    let base_src = r#"pub fn helper() -> i32 {
    42
}

pub fn u1(x: i32) -> i32 {
    if x > 10 { x + 1 } else { x - 1 }
}

pub fn u2(x: i32) -> i32 {
    if x > 20 { x + 2 } else { x - 2 }
}

pub fn u3(x: i32) -> i32 {
    if x > 30 { x + 3 } else { x - 3 }
}

pub fn u4(x: i32) -> i32 {
    if x > 40 { x + 4 } else { x - 4 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suite() {
        assert_eq!(helper(), 42);
        assert_eq!(u1(15), 16);
        assert_eq!(u1(5), 4);
        assert_eq!(u2(25), 27);
        assert_eq!(u2(5), 3);
        assert_eq!(u3(35), 38);
        assert_eq!(u3(5), 2);
        assert_eq!(u4(45), 49);
        assert_eq!(u4(5), 1);
    }
}
"#;
    let dir = temp_crate("weakened-lazy-precheck", base_src);
    let base = git(&dir, &["rev-parse", "HEAD"]);

    // Remove `helper()` and its test assertion -> old tests no longer compile against current code.
    let current = base_src
        .replace("pub fn helper() -> i32 {\n    42\n}\n\n", "")
        .replace("        assert_eq!(helper(), 42);\n", "");
    fs::write(dir.join("src/lib.rs"), &current).unwrap();

    let run = tmt(
        &dir,
        &["--since", &base, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(run.code, 0, "stdout={}\nstderr={}", run.stdout, run.stderr);
    let json: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(
        json["weakened_checks"]["skipped_reason"], "incompatible_previous_tests",
        "{json:#}"
    );
    let evaluated = json["weakened_checks"]["evaluated"].as_u64().unwrap();
    let skipped = json["weakened_checks"]["not_evaluated"].as_u64().unwrap();
    assert_eq!(
        evaluated, 1,
        "lazy precheck should stop after 1 canary survivor: {json:#}"
    );
    assert!(
        skipped >= 10,
        "expected remaining beyond mutants to be skipped, got {skipped}: {json:#}"
    );
    assert_eq!(json["evaluation"], "partial", "{json:#}");

    // Even with `--quiet`, text and markdown summaries must surface the skip reason.
    let text_run = tmt(&dir, &["--since", &base, "--quiet", "--no-effects"]);
    assert_eq!(text_run.code, 0);
    assert!(
        text_run.stdout.contains(
            "weakened-test checks: skipped (earlier tests did not pass against current code"
        ),
        "{}",
        text_run.stdout
    );
    let md_run = tmt(
        &dir,
        &[
            "--since",
            &base,
            "--format",
            "markdown",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(md_run.code, 0);
    assert!(
        md_run.stdout.contains(
            "**Weakened-test checks**: skipped (earlier tests did not pass against current code"
        ),
        "{}",
        md_run.stdout
    );
}

#[test]
fn outside_package_diff_vs_pure_test_failure_boundary_and_isolate_tests_relisting() {
    // Part A: Pure test-only change where base tests were broken -> MUST NOT be treated as
    // `incompatible_previous_tests`, MUST exit 3 (`incomplete_evaluation`).
    let broken_base_src = r#"pub fn check_limit(x: i32) -> bool {
    x >= 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t() {
        assert!(check_limit(20));
        assert!(!check_limit(5));
        assert!(check_limit(0), "broken at base revision");
    }
}
"#;
    let dir_pure = temp_crate("weakened-pure-test-fail", broken_base_src);
    let base_pure = git(&dir_pure, &["rev-parse", "HEAD"]);
    // Fix only the test (zero production changes anywhere in the repository!).
    let fixed_test_src = broken_base_src.replace(
        "        assert!(check_limit(0), \"broken at base revision\");\n",
        "",
    );
    fs::write(dir_pure.join("src/lib.rs"), &fixed_test_src).unwrap();

    let pure_run = tmt(
        &dir_pure,
        &["--since", &base_pure, "--json", "--quiet", "--no-effects"],
    );
    let pure_json: Value = serde_json::from_str(&pure_run.stdout).unwrap();
    assert_eq!(
        pure_json["weakened_checks"]["skipped_reason"], "previous_tests_failed",
        "{pure_json:#}"
    );
    assert_eq!(
        pure_run.code, 3,
        "pure test-only change with failing base tests must exit 3, not 0:\n{}\n{}",
        pure_run.stdout, pure_run.stderr
    );

    // Part B: Sibling crate in same Git repo renamed/removed a module while analysed package `app`
    // ONLY touched its inline unit test -> Git top-level `--no-renames` detects production change
    // -> `incompatible_previous_tests` -> exit 0.
    let ws = Path::new(env!("CARGO_TARGET_TMPDIR")).join("weakened-ws-rename");
    let _ = fs::remove_dir_all(&ws);
    fs::create_dir_all(ws.join("crates/dep/src")).unwrap();
    fs::create_dir_all(ws.join("crates/app/src")).unwrap();
    fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/dep\", \"crates/app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(ws.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    fs::write(
        ws.join("crates/dep/Cargo.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(ws.join("crates/dep/src/lib.rs"), "pub mod old_mod;\n").unwrap();
    fs::write(
        ws.join("crates/dep/src/old_mod.rs"),
        "pub fn magic() -> i32 { 7 }\n",
    )
    .unwrap();
    fs::write(
        ws.join("crates/app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
    )
    .unwrap();
    let app_base = r#"pub fn score(v: i32) -> bool {
    v >= 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks() {
        assert_eq!(dep::old_mod::magic(), 7);
        assert!(score(20));
        assert!(!score(5));
    }
}
"#;
    fs::write(ws.join("crates/app/src/lib.rs"), app_base).unwrap();
    git(&ws, &["init", "-q"]);
    git(&ws, &["config", "user.name", "Test"]);
    git(&ws, &["config", "user.email", "test@example.com"]);
    // Enable git rename detection to verify `--no-renames` handles 100%-identical renames.
    git(&ws, &["config", "diff.renames", "true"]);
    git(&ws, &["add", "-A"]);
    git(&ws, &["commit", "-q", "-m", "ws-base"]);
    let ws_base = git(&ws, &["rev-parse", "HEAD"]);

    // Rename `old_mod.rs` -> `new_mod.rs` in `dep`, and update ONLY the test in `app`.
    fs::rename(
        ws.join("crates/dep/src/old_mod.rs"),
        ws.join("crates/dep/src/new_mod.rs"),
    )
    .unwrap();
    fs::write(ws.join("crates/dep/src/lib.rs"), "pub mod new_mod;\n").unwrap();
    fs::write(
        ws.join("crates/app/src/lib.rs"),
        app_base.replace("dep::old_mod::magic()", "dep::new_mod::magic()"),
    )
    .unwrap();

    let ws_run = tmt(
        &ws,
        &[
            "-p",
            "app",
            "--since",
            &ws_base,
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(
        ws_run.code, 0,
        "stdout={}\nstderr={}",
        ws_run.stdout, ws_run.stderr
    );
    let ws_json: Value = serde_json::from_str(&ws_run.stdout).unwrap();
    assert_eq!(
        ws_json["weakened_checks"]["skipped_reason"], "incompatible_previous_tests",
        "{ws_json:#}"
    );

    // Part C: `--isolate-tests` with a DELETED unit test + progress breakdown on stderr.
    let iso_base_src = r#"pub fn eligible(age: u32) -> bool {
    age >= 18
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundary_18() {
        assert!(eligible(18));
    }

    #[test]
    fn general() {
        assert!(eligible(25));
        assert!(!eligible(17));
    }
}
"#;
    let dir_iso = temp_crate("weakened-isolate", iso_base_src);
    let base_iso = git(&dir_iso, &["rev-parse", "HEAD"]);
    // Delete `fn boundary_18()` completely!
    let iso_edited = iso_base_src.replace(
        "    #[test]\n    fn boundary_18() {\n        assert!(eligible(18));\n    }\n\n",
        "",
    );
    fs::write(dir_iso.join("src/lib.rs"), &iso_edited).unwrap();

    let iso_run = tmt(
        &dir_iso,
        &[
            "--since",
            &base_iso,
            "--isolate-tests",
            "--json",
            "--no-effects",
        ],
    );
    assert_eq!(
        iso_run.code, 2,
        "stdout={}\nstderr={}",
        iso_run.stdout, iso_run.stderr
    );
    let iso_json: Value = serde_json::from_str(&iso_run.stdout).unwrap();
    assert_eq!(
        iso_json["weakened"].as_array().unwrap().len(),
        1,
        "--isolate-tests must re-list deleted `boundary_18` test in earlier binary: {iso_json:#}"
    );
    assert_eq!(iso_json["weakened_checks"]["weakened"], 1, "{iso_json:#}");
    assert!(
        iso_run
            .stderr
            .contains("unchanged mutants for weakened tests since"),
        "expected progress notice on stderr:\n{}",
        iso_run.stderr
    );
}

#[cfg(unix)]
#[test]
fn sigint_during_earlier_comparison_preserves_scoped_and_marks_pending_without_false_gaps() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("weakened-sigint-phase6c");
    let _ = fs::remove_dir_all(&dir);
    let marker = dir.join("earlier_mutant_running.pid");
    let marker_str = marker.to_str().unwrap();

    // Base revision has `old_slow_guard` which sleeps ONLY when `TMT_MUTANT` is set (i.e. inside
    // Phase 6c's `mutants, earlier tests`, AFTER `earlier` baseline passed without `TMT_MUTANT`!).
    let base_src = format!(
        r#"pub fn scoped_fn(x: i32) -> bool {{
    x >= 10
}}

pub fn unchanged_fn(age: u32) -> bool {{
    age >= 18
}}

#[cfg(test)]
mod tests {{
    use super::*;

    #[test]
    fn old_slow_guard() {{
        if std::env::var_os("TMT_MUTANT").is_some() {{
            let _ = std::fs::write({marker_str:?}, std::process::id().to_string());
            std::thread::sleep(std::time::Duration::from_secs(30));
        }}
        assert!(unchanged_fn(18));
    }}

    #[test]
    fn suite() {{
        assert!(scoped_fn(20));
        assert!(!scoped_fn(5));
        assert!(unchanged_fn(25));
        assert!(!unchanged_fn(17));
    }}
}}
"#
    );
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"weakened-sigint\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.join(".gitignore"),
        "target/\nCargo.lock\nearlier_mutant_running.pid\nwork/\n",
    )
    .unwrap();
    fs::write(dir.join("src/lib.rs"), &base_src).unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["config", "user.name", "Test"]);
    git(&dir, &["config", "user.email", "test@example.com"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "base"]);
    let base = git(&dir, &["rev-parse", "HEAD"]);

    // Edit `scoped_fn` (`x >= 10` -> `x >= 12`, leaving a boundary gap at 12) AND delete
    // `old_slow_guard` from current tests so current tests run fast and let `age >= 19` survive!
    let old_fn_block = format!(
        "    #[test]\n    fn old_slow_guard() {{\n        if std::env::var_os(\"TMT_MUTANT\").is_some() {{\n            let _ = std::fs::write({marker_str:?}, std::process::id().to_string());\n            std::thread::sleep(std::time::Duration::from_secs(30));\n        }}\n        assert!(unchanged_fn(18));\n    }}\n\n"
    );
    let current_src = base_src
        .replace("x >= 10", "x >= 12")
        .replace(&old_fn_block, "");
    fs::write(dir.join("src/lib.rs"), &current_src).unwrap();

    let work = dir.join("work");
    let work_str = work.to_str().unwrap();
    let mut child = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&dir)
        .args([
            "--since",
            &base,
            "--work-dir",
            work_str,
            "--json",
            "--no-effects",
            "--timeout",
            "60",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let wait_start = Instant::now();
    while !marker.is_file() {
        if let Some(status) = child.try_wait().unwrap() {
            let out = child.wait_with_output().unwrap();
            panic!(
                "cargo-tmt exited early ({status:?}) before Phase 6c marker:\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
        }
        assert!(
            wait_start.elapsed() < Duration::from_secs(45),
            "timed out waiting for Phase 6c marker"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    assert_eq!(unsafe { kill(child.id() as i32, 2) }, 0);
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(130),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let json: Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert_eq!(json["interrupted"], true, "{json:#}");
    // Scoped changed-line gap (`x >= 12`) MUST be reported, while uncompared `unchanged_fn`
    // (`age >= 18`) MUST NOT be reported as a gap or weakened test!
    let codes: Vec<&str> = json["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["code"].as_str().unwrap())
        .collect();
    assert_eq!(codes, ["x >= 12"], "{json:#}");
    assert!(json["weakened"].is_null(), "{json:#}");
    assert!(
        json["survivor_breakdown"]["unchanged_not_compared"]
            .as_u64()
            .unwrap()
            >= 1,
        "{json:#}"
    );
    assert!(
        json["weakened_checks"]["pending_comparison"]
            .as_u64()
            .unwrap()
            >= 1,
        "{json:#}"
    );

    // Follow-on `--no-weakened-tests` run reusing the same `--work-dir` must succeed cleanly
    // without executing any stale `earlier` binary left behind by the interrupted Phase 6c build.
    let follow = tmt(
        &dir,
        &[
            "--since",
            &base,
            "--no-weakened-tests",
            "--work-dir",
            work_str,
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(
        follow.code, 2,
        "stdout={}\nstderr={}",
        follow.stdout, follow.stderr
    );
    let follow_json: Value = serde_json::from_str(&follow.stdout).unwrap();
    let follow_codes: Vec<&str> = follow_json["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["code"].as_str().unwrap())
        .collect();
    assert_eq!(follow_codes, ["x >= 12"], "{follow_json:#}");
}
