mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{OutputWithinLimit, fixture_command};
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
        .output_within_limit()
        .unwrap();
    Run {
        code: output.status.code().unwrap(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = common::git_command(dir)
        .args(args)
        .output_within_limit()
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
                    ..Default::default()
                },
                survivors: vec!["delete `scoped_call();`".into()],
                tests: vec!["tests::scoped".into()],
                effects: vec![],
                effects_of: None,
                effects_missing: None,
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
                        ..Default::default()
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
                        ..Default::default()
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
            narrowed_to_changed_fns: false,
            narrowed_out_sites: 0,
            narrowed_out_mutants: 0,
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
                        WeakenedSkipReason::NoMatchingPreviousTests => "no_matching_previous_tests",
                        WeakenedSkipReason::PreviousTestsFailed => "previous_tests_failed",
                        WeakenedSkipReason::PreviousTestsTimedOut => "previous_tests_timed_out",
                        WeakenedSkipReason::PreviousTestsUnable => "previous_tests_unable",
                        WeakenedSkipReason::Capped => "capped",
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
        if std::env::var_os("TMT_MUTANT").is_some()
            && !std::path::Path::new({marker_str:?}).is_file()
        {{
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
        "target/\nCargo.lock\nearlier_mutant_running.pid\nwork/\nwork-clean/\n",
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
        "    #[test]\n    fn old_slow_guard() {{\n        if std::env::var_os(\"TMT_MUTANT\").is_some()\n            && !std::path::Path::new({marker_str:?}).is_file()\n        {{\n            let _ = std::fs::write({marker_str:?}, std::process::id().to_string());\n            std::thread::sleep(std::time::Duration::from_secs(30));\n        }}\n        assert!(unchanged_fn(18));\n    }}\n\n"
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
            "--checkpoint",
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
            let out = common::wait_within_limit(child).unwrap();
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
    let out = common::wait_within_limit(child).unwrap();
    assert_eq!(
        out.status.code(),
        Some(130),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_json_reconciles(&json);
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

    // Resuming with the SAME `--since <base> --checkpoint --work-dir` arguments must reuse
    // Phase 6a/6b checkpoint outcomes and match a fresh uninterrupted run!
    let resumed = tmt(
        &dir,
        &[
            "--since",
            &base,
            "--checkpoint",
            "--work-dir",
            work_str,
            "--json",
            "--quiet",
            "--no-effects",
            "--timeout",
            "60",
        ],
    );
    assert_eq!(resumed.code, 2, "stderr: {}", resumed.stderr);
    let resumed_json: Value = serde_json::from_str(&resumed.stdout).unwrap();
    assert_json_reconciles(&resumed_json);
    assert!(
        resumed_json["checkpoint_reused"].as_u64().unwrap_or(0) >= 1,
        "{resumed_json:#}"
    );

    let clean_work = dir.join("work-clean");
    let clean = tmt(
        &dir,
        &[
            "--since",
            &base,
            "--work-dir",
            clean_work.to_str().unwrap(),
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(clean.code, 2, "stderr: {}", clean.stderr);
    let clean_json: Value = serde_json::from_str(&clean.stdout).unwrap();
    assert_eq!(resumed_json["findings"], clean_json["findings"]);
    assert_eq!(resumed_json["weakened"], clean_json["weakened"]);
    assert_eq!(
        resumed_json["weakened_checks"],
        clean_json["weakened_checks"]
    );

    // Follow-on `--no-weakened-tests` run reusing the same `--work-dir` must also succeed cleanly.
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

#[cfg(unix)]
#[test]
fn round1_checkpoint_single_canary_doctest_false_no_verify_and_quiet_formats() {
    use std::os::unix::fs::PermissionsExt;

    let real_cargo_out = Command::new("sh")
        .args(["-c", "command -v cargo"])
        .output_within_limit()
        .unwrap();
    let real_cargo = String::from_utf8(real_cargo_out.stdout)
        .unwrap()
        .trim()
        .to_string();

    let dir = temp_crate(
        "weakened-canary-cp",
        r#"pub fn only_canary<'a>(x: i32, pair: &'a (i32, i32)) -> &'a i32 {
    if x >= 10 { &pair.0 } else { &pair.1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check() {
        let p = (1, 0);
        assert_eq!(*only_canary(10, &p), 1);
        assert_eq!(*only_canary(9, &p), 0);
    }
}
"#,
    )
    .canonicalize()
    .unwrap();
    let wrap_dir = dir.join("wrap-bin");
    fs::create_dir_all(&wrap_dir).unwrap();
    let build_log = dir.join("cargo_builds.log");
    let wrapper = wrap_dir.join("cargo");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"test\" ] && [ \"$2\" = \"--no-run\" ]; then\n  echo build >> {:?}\nfi\nexec {:?} \"$@\"\n",
            build_log, real_cargo
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"weakened-canary-cp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\ndoctest = false\n",
    )
    .unwrap();
    fs::write(
        dir.join(".gitignore"),
        "target/\nCargo.lock\ntmt.toml\ncargo_builds.log\nwrap-bin/\nwork-cp/\n",
    )
    .unwrap();
    git(&dir, &["add", "-A"]);
    git(
        &dir,
        &["commit", "-q", "-m", "setup wrapper and doctest=false"],
    );
    let base = git(&dir, &["rev-parse", "HEAD"]);

    // Make `check()` trace only `x = 20` (1-job `OneSided` canary in `beyond`), while killing
    // `Const(true)` during mutant execution via `TMT_MUTANT`.
    fs::write(
        dir.join("src/lib.rs"),
        r#"pub fn only_canary<'a>(x: i32, pair: &'a (i32, i32)) -> &'a i32 {
    if x >= 10 { &pair.0 } else { &pair.1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check() {
        let p = (1, 0);
        assert_eq!(*only_canary(20, &p), 1);
        if std::env::var_os("TMT_MUTANT").is_some() {
            assert_eq!(*only_canary(5, &p), 0);
        }
    }
}
"#,
    )
    .unwrap();

    let path_with_wrap = format!(
        "{}:{}",
        wrap_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let run_wrapped = |args: &[&str]| -> Run {
        let out = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
            .arg(&dir)
            .args(args)
            .env("PATH", &path_with_wrap)
            .output_within_limit()
            .unwrap();
        Run {
            code: out.status.code().unwrap(),
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8(out.stderr).unwrap(),
        }
    };
    let count_builds = |log: &Path| -> usize {
        fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter(|l| *l == "build")
            .count()
    };

    // 1. Exact Cargo build counts (0 repair rounds):
    // - 0 `beyond` survivors -> 1 `cargo test --no-run` build;
    // - `>= 1` `beyond` survivor under `[lib] doctest = false` + `--doc` -> 3 builds (NOT 5!).
    let _ = fs::remove_file(&build_log);
    let zero_surv = run_wrapped(&["--since", &base, "--json", "--quiet", "--no-effects"]);
    assert_eq!(
        zero_surv.code, 0,
        "stderr: {}\nstdout: {}",
        zero_surv.stderr, zero_surv.stdout
    );
    assert_eq!(
        count_builds(&build_log),
        1,
        "expected 1 build when 0 beyond survivors"
    );
    let zero_json: Value = serde_json::from_str(&zero_surv.stdout).unwrap();
    assert_json_reconciles(&zero_json);
    assert_eq!(
        zero_json["weakened_checks"]["evaluated"],
        zero_json["weakened_checks"]["killed"]
    );

    // 1b. Exact 1-job `beyond` predicted-gap canary killed by current tests under `--checkpoint`
    // (regression test for double `PhaseCompleted` when `beyond_jobs.len() == 1`).
    let one_job_dir = temp_crate(
        "weakened-1job-cp",
        r#"pub struct Out(pub i32);

pub fn one_job(a: i32, b: i32) -> Out {
    Out(a.max(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check() {
        assert_eq!(one_job(10, 2).0, 10);
    }
}
"#,
    );
    let one_job_base = git(&one_job_dir, &["rev-parse", "HEAD"]);
    fs::write(
        one_job_dir.join("src/lib.rs"),
        r#"pub struct Out(pub i32);

pub fn one_job(a: i32, b: i32) -> Out {
    Out(a.max(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check() {
        assert_eq!(one_job(5, 5).0, 5);
        if std::env::var_os("TMT_MUTANT").is_some() {
            assert_eq!(one_job(10, 2).0, 10);
        }
    }
}
"#,
    )
    .unwrap();
    let work_cp = one_job_dir.join("target/tmt-cp");
    let work_cp_str = work_cp.to_str().unwrap();
    let cp1 = tmt(
        &one_job_dir,
        &[
            "--since",
            &one_job_base,
            "--checkpoint",
            "--work-dir",
            work_cp_str,
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(
        cp1.code, 0,
        "stderr: {}\nstdout: {}",
        cp1.stderr, cp1.stdout
    );
    let cp1_json: Value = serde_json::from_str(&cp1.stdout).unwrap();
    assert_json_reconciles(&cp1_json);
    assert_eq!(cp1_json["weakened_checks"]["evaluated"], 1, "{cp1_json:#}");
    assert_eq!(cp1_json["weakened_checks"]["killed"], 1, "{cp1_json:#}");

    let cp2 = tmt(
        &one_job_dir,
        &[
            "--since",
            &one_job_base,
            "--checkpoint",
            "--work-dir",
            work_cp_str,
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(
        cp2.code, 0,
        "stderr: {}\nstdout: {}",
        cp2.stderr, cp2.stdout
    );
    let cp2_json: Value = serde_json::from_str(&cp2.stdout).unwrap();
    assert_eq!(cp2_json["checkpoint_reused"], 1, "{cp2_json:#}");

    // 2. `[lib] doctest = false` with `--since <base> --doc` when a `beyond` survivor triggers
    // earlier-test comparison: must run 3 builds (NOT 5 — no double Phase 6c fallback!),
    // and `--no-verify` must still mark weakened `InputGap` as `verified: true`.
    fs::write(
        dir.join("src/lib.rs"),
        r#"pub fn only_canary<'a>(x: i32, pair: &'a (i32, i32)) -> &'a i32 {
    if x >= 10 { &pair.0 } else { &pair.1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check() {
        let p = (1, 0);
        assert_eq!(*only_canary(20, &p), 1);
        assert_eq!(*only_canary(5, &p), 0);
    }
}
"#,
    )
    .unwrap();
    let _ = fs::remove_file(&build_log);
    let doc_run = run_wrapped(&[
        "--since",
        &base,
        "--doc",
        "--no-verify",
        "--json",
        "--quiet",
        "--no-effects",
    ]);
    assert_eq!(
        doc_run.code, 2,
        "stderr: {}\nstdout: {}",
        doc_run.stderr, doc_run.stdout
    );
    assert_eq!(
        count_builds(&build_log),
        3,
        "expected 3 builds (instrumented + earlier + restore) with doctest=false --doc"
    );
    let doc_json: Value = serde_json::from_str(&doc_run.stdout).unwrap();
    assert_eq!(doc_json["findings"][0]["verified"], true, "{doc_json:#}");
    assert_json_reconciles(&doc_json);

    // 3. Real CLI `--quiet` across all 5 output formats (`text`, `json`, `jsonl`, `markdown`, `markdown-summary`).
    for fmt in ["text", "json", "jsonl", "markdown", "markdown-summary"] {
        let out = run_wrapped(&[
            "--since",
            &base,
            "--no-verify",
            "--format",
            fmt,
            "--quiet",
            "--no-effects",
        ]);
        assert_eq!(out.code, 2, "fmt={fmt} stderr={}", out.stderr);
        match fmt {
            "json" => {
                let json: Value = serde_json::from_str(&out.stdout).unwrap();
                assert_json_reconciles(&json);
                assert_eq!(json["weakened_checks"]["weakened"], 1);
            }
            "jsonl" => {
                let record: Value = serde_json::from_str(out.stdout.trim()).unwrap();
                let json = &record["report"];
                assert_json_reconciles(json);
                assert_eq!(json["weakened_checks"]["weakened"], 1);
            }
            "text" | "markdown" | "markdown-summary" => {
                assert_eq!(
                    out.stdout
                        .to_ascii_lowercase()
                        .matches("weakened-test checks")
                        .count(),
                    1,
                    "fmt={fmt} output:\n{}",
                    out.stdout
                );
                assert!(
                    !out.stdout.contains("not re-run to confirm"),
                    "fmt={fmt} output:\n{}",
                    out.stdout
                );
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn round1_runtime_source_read_siteless_helper_and_audit_post_kill() {
    // 1. Runtime source-reading current test + site-less `src/helper.rs` with inline test edits!
    // If `src/lib.rs` on disk were left at `earlier` while `SavedExecutable` ran remaining
    // `beyond` jobs, `second_unchanged` would be falsely killed by `read_to_string("src/lib.rs")`!
    let dir = temp_crate(
        "weakened-runtime-src",
        r#"mod helper;

pub fn first_unchanged(x: i32) -> bool {
    x >= 10
}

pub fn second_unchanged(y: i32) -> bool {
    let mut acc = y + 1;
    acc += 0;
    acc > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_both() {
        assert!(first_unchanged(10));
        assert!(!first_unchanged(9));
        assert!(second_unchanged(1));
        assert!(!second_unchanged(-1));
    }
}
"#,
    );
    fs::write(
        dir.join("src/helper.rs"),
        r#"pub const HELPER_CONST: i32 = 7;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn const_ok() {
        assert_eq!(HELPER_CONST, 7);
    }
}
"#,
    )
    .unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "add siteless helper"]);
    let base = git(&dir, &["rev-parse", "HEAD"]);

    // Weaken `guard_both` on BOTH `first_unchanged` (`x = 10` removed) AND `second_unchanged`
    // (`acc + 1` -> `acc - 1` or `second_unchanged(100)`), AND assert a runtime marker in `src/lib.rs`,
    // AND edit the inline test in site-less `src/helper.rs`!
    fs::write(
        dir.join("src/lib.rs"),
        r#"mod helper;

pub fn first_unchanged(x: i32) -> bool {
    x >= 10
}

pub fn second_unchanged(y: i32) -> bool {
    let mut acc = y + 1;
    acc += 0;
    acc > 0
}

// CURRENT_TREE_MARKER_V2
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_both() {
        let disk = std::fs::read_to_string("src/lib.rs").unwrap();
        assert!(disk.contains("CURRENT_TREE_MARKER_V2"), "saw stale source on disk!");
        assert!(first_unchanged(20));
        assert!(!first_unchanged(5));
        assert!(second_unchanged(100));
    }
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("src/helper.rs"),
        r#"pub const HELPER_CONST: i32 = 7;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn const_ok() {
        assert_eq!(HELPER_CONST + 0, 7);
    }
}
"#,
    )
    .unwrap();

    let res = tmt(
        &dir,
        &[
            "--since",
            &base,
            "-j",
            "1",
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(
        res.code, 2,
        "stderr: {}\nstdout: {}",
        res.stderr, res.stdout
    );
    let json: Value = serde_json::from_str(&res.stdout).unwrap();
    assert_json_reconciles(&json);
    // BOTH `first_unchanged` (predicted canary that triggered precheck) AND `second_unchanged`
    // (`y + 1`, run on `SavedExecutable` AFTER precheck while reading `src/lib.rs` from disk!)
    // must survive current tests, get killed by `base` tests, and be reported as `[weakened]`!
    let items: Vec<&str> = json["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["item"].as_str().unwrap())
        .collect();
    assert!(
        items.contains(&"first_unchanged") && items.contains(&"second_unchanged"),
        "expected both weakened functions, got {items:?}:\n{json:#}"
    );

    // 2. `--audit` post-kill on a `beyond` candidate (namesake thread pattern):
    // selected run lets `beyond` mutant survive, `--audit 100` kills it across full suite;
    // `weakened_checks.killed` must include the post-audit kill and `counts_reconcile()` must hold!
    let audit_dir = temp_crate(
        "weakened-audit-postkill",
        r#"pub fn compute(x: i32) -> i32 {
    x + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoy() {}

    #[test]
    fn real_caller() {
        let got = std::thread::Builder::new()
            .name("tests::decoy".into())
            .spawn(|| compute(4))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(got, 5);
    }
}
"#,
    );
    let audit_base = git(&audit_dir, &["rev-parse", "HEAD"]);
    let edited_audit = fs::read_to_string(audit_dir.join("src/lib.rs"))
        .unwrap()
        .replace("fn decoy() {}", "fn decoy() { let _ = 1; }");
    fs::write(audit_dir.join("src/lib.rs"), edited_audit).unwrap();

    let aud = tmt(
        &audit_dir,
        &["--since", &audit_base, "--audit", "100", "--no-effects"],
    );
    assert_eq!(
        aud.code, 2,
        "stderr: {}\nstdout: {}",
        aud.stderr, aud.stdout
    );
    assert!(
        aud.stdout
            .contains("scoped changes: 0 sites, 0 findings, 0 mutants run (0 killed)"),
        "stdout:\n{}",
        aud.stdout
    );

    let aud_json = tmt(
        &audit_dir,
        &[
            "--since",
            &audit_base,
            "--audit",
            "100",
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(aud_json.code, 2, "stderr: {}", aud_json.stderr);
    let aud_val: Value = serde_json::from_str(&aud_json.stdout).unwrap();
    assert_json_reconciles(&aud_val);
    assert_eq!(
        aud_val["weakened_checks"]["evaluated"],
        aud_val["mutants_run"]
    );
    assert_eq!(
        aud_val["weakened_checks"]["killed"],
        aud_val["mutants_killed"]
    );
}

#[test]
fn round1_production_vs_test_module_graph_boundaries() {
    // Case A: `[lib] path = "checks/lib.rs"` + `[[test]] path = "checks/main.rs"` in the same dir!
    // Modifying production `checks/lib.rs` while old inline test fails against current code must
    // classify as `incompatible_previous_tests` (exit 0), NOT `previous_tests_failed`!
    let dir_a = Path::new(env!("CARGO_TARGET_TMPDIR")).join("weakened-checks-dir");
    let _ = fs::remove_dir_all(&dir_a);
    fs::create_dir_all(dir_a.join("checks")).unwrap();
    fs::write(
        dir_a.join("Cargo.toml"),
        r#"[package]
name = "weakened-checks-dir"
version = "0.1.0"
edition = "2021"

[lib]
path = "checks/lib.rs"

[[test]]
name = "suite"
path = "checks/main.rs"
"#,
    )
    .unwrap();
    fs::write(dir_a.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    fs::write(
        dir_a.join("checks/lib.rs"),
        r#"pub fn unchanged_gate(x: i32) -> bool {
    x >= 10
}

pub fn prod_mode() -> i32 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t() {
        assert_eq!(prod_mode(), 1);
        assert!(unchanged_gate(10));
        assert!(!unchanged_gate(9));
    }
}
"#,
    )
    .unwrap();
    fs::write(
        dir_a.join("checks/main.rs"),
        "#[test]\nfn it() { assert_eq!(weakened_checks_dir::prod_mode(), 1); }\n",
    )
    .unwrap();
    git(&dir_a, &["init", "-q"]);
    git(&dir_a, &["config", "user.name", "Test"]);
    git(&dir_a, &["config", "user.email", "test@example.com"]);
    git(&dir_a, &["add", "-A"]);
    git(&dir_a, &["commit", "-q", "-m", "base"]);
    let base_a = git(&dir_a, &["rev-parse", "HEAD"]);

    // Change `prod_mode() -> 2` in `checks/lib.rs` + update tests (leaving `unchanged_gate(20)` so
    // `unchanged_gate` has a `beyond` survivor that triggers lazy precheck; old `prod_mode() == 1` fails!).
    fs::write(
        dir_a.join("checks/lib.rs"),
        r#"pub fn unchanged_gate(x: i32) -> bool {
    x >= 10
}

pub fn prod_mode() -> i32 {
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t() {
        assert_eq!(prod_mode(), 2);
        assert!(unchanged_gate(20));
        assert!(!unchanged_gate(9));
    }
}
"#,
    )
    .unwrap();
    fs::write(
        dir_a.join("checks/main.rs"),
        "#[test]\nfn it() { assert_eq!(weakened_checks_dir::prod_mode(), 2); }\n",
    )
    .unwrap();
    let res_a = tmt(
        &dir_a,
        &["--since", &base_a, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(
        res_a.code, 0,
        "stderr: {}\nstdout: {}",
        res_a.stderr, res_a.stdout
    );
    let json_a: Value = serde_json::from_str(&res_a.stdout).unwrap();
    assert_eq!(
        json_a["weakened_checks"]["skipped_reason"], "incompatible_previous_tests",
        "{json_a:#}"
    );
    // `checks/main.rs` is an integration test, whereas `checks/lib.rs` must NOT appear in `unassessed_test_changes`!
    assert_eq!(
        json_a["unassessed_test_changes"],
        serde_json::json!(["checks/main.rs"]),
        "{json_a:#}"
    );

    // Case B: `#[path = "../tests/shared.rs"]` production module AND `include_str!("data.txt")`!
    let dir_b = temp_crate(
        "weakened-path-and-data",
        r#"#[path = "../tests/shared.rs"]
pub mod shared;

pub fn unchanged_gate(x: i32) -> bool {
    x >= 10
}

pub fn banner() -> &'static str {
    include_str!("data.txt")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t() {
        assert_eq!(shared::val(), 1);
        assert_eq!(banner().trim(), "v1");
        assert!(unchanged_gate(10));
        assert!(!unchanged_gate(9));
    }
}
"#,
    );
    fs::create_dir_all(dir_b.join("tests")).unwrap();
    fs::write(dir_b.join("tests/shared.rs"), "pub fn val() -> i32 { 1 }\n").unwrap();
    fs::write(dir_b.join("src/data.txt"), "v1\n").unwrap();
    git(&dir_b, &["add", "-A"]);
    git(&dir_b, &["commit", "-q", "-m", "add shared and data"]);
    let base_b = git(&dir_b, &["rev-parse", "HEAD"]);

    // B1: Change ONLY `tests/shared.rs` (`1` -> `2`) + inline test in `src/lib.rs`.
    fs::write(dir_b.join("tests/shared.rs"), "pub fn val() -> i32 { 2 }\n").unwrap();
    fs::write(
        dir_b.join("src/lib.rs"),
        fs::read_to_string(dir_b.join("src/lib.rs"))
            .unwrap()
            .replace(
                "assert_eq!(shared::val(), 1);",
                "assert_eq!(shared::val(), 2);",
            )
            .replace(
                "assert!(unchanged_gate(10));",
                "assert!(unchanged_gate(20));",
            ),
    )
    .unwrap();
    let res_b1 = tmt(
        &dir_b,
        &["--since", &base_b, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(
        res_b1.code, 0,
        "stderr: {}\nstdout: {}",
        res_b1.stderr, res_b1.stdout
    );
    let json_b1: Value = serde_json::from_str(&res_b1.stdout).unwrap();
    assert_eq!(
        json_b1["weakened_checks"]["skipped_reason"], "incompatible_previous_tests",
        "{json_b1:#}"
    );
    assert!(json_b1["unassessed_test_changes"].is_null(), "{json_b1:#}");

    // B2: Reset `tests/shared.rs`, change ONLY `src/data.txt` (`v1` -> `v2`) + inline test in `src/lib.rs`.
    git(&dir_b, &["checkout", "--", "tests/shared.rs", "src/lib.rs"]);
    fs::write(dir_b.join("src/data.txt"), "v2\n").unwrap();
    fs::write(
        dir_b.join("src/lib.rs"),
        fs::read_to_string(dir_b.join("src/lib.rs"))
            .unwrap()
            .replace(
                "assert_eq!(banner().trim(), \"v1\");",
                "assert_eq!(banner().trim(), \"v2\");",
            )
            .replace(
                "assert!(unchanged_gate(10));",
                "assert!(unchanged_gate(20));",
            ),
    )
    .unwrap();
    let res_b2 = tmt(
        &dir_b,
        &["--since", &base_b, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(
        res_b2.code, 0,
        "stderr: {}\nstdout: {}",
        res_b2.stderr, res_b2.stdout
    );
    let json_b2: Value = serde_json::from_str(&res_b2.stdout).unwrap();
    assert_eq!(
        json_b2["weakened_checks"]["skipped_reason"], "incompatible_previous_tests",
        "{json_b2:#}"
    );

    // Case C: Pure test-only `#[cfg(test)] mod helpers;` (`src/helpers.rs`) edited alongside
    // `src/lib.rs` inline test when old tests failed at `base` (zero production changes!):
    // MUST NOT be swallowed as `incompatible_previous_tests`; must report `previous_tests_failed` and exit 3!
    let dir_c = temp_crate(
        "weakened-cfg-test-helpers",
        r#"pub fn unchanged_gate(x: i32) -> bool {
    x >= 10
}

#[cfg(test)]
mod helpers;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broken_at_base() {
        assert!(helpers::base_ok());
        assert!(unchanged_gate(20));
    }
}
"#,
    );
    fs::write(
        dir_c.join("src/helpers.rs"),
        "pub fn base_ok() -> bool { false }\n",
    )
    .unwrap();
    git(&dir_c, &["add", "-A"]);
    git(
        &dir_c,
        &["commit", "-q", "-m", "broken test helper at base"],
    );
    let base_c = git(&dir_c, &["rev-parse", "HEAD"]);

    // Fix ONLY `src/helpers.rs` (`false` -> `true`) and touch inline test in `src/lib.rs`.
    fs::write(
        dir_c.join("src/helpers.rs"),
        "pub fn base_ok() -> bool { true }\n",
    )
    .unwrap();
    fs::write(
        dir_c.join("src/lib.rs"),
        fs::read_to_string(dir_c.join("src/lib.rs"))
            .unwrap()
            .replace(
                "assert!(unchanged_gate(20));",
                "assert!(unchanged_gate(20));\n        assert!(!unchanged_gate(5));",
            ),
    )
    .unwrap();

    let res_c = tmt(
        &dir_c,
        &["--since", &base_c, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(
        res_c.code, 3,
        "pure test-only old failure with #[cfg(test)] mod helpers must exit 3:\nstderr={}\nstdout={}",
        res_c.stderr, res_c.stdout
    );
    let json_c: Value = serde_json::from_str(&res_c.stdout).unwrap();
    assert_eq!(
        json_c["weakened_checks"]["skipped_reason"], "previous_tests_failed",
        "{json_c:#}"
    );
}

#[test]
fn round1_multi_confirm_beyond_gap_reports_only_weakened_thresholds_and_reconciles() {
    // At `base`, tests checked `gate(12)` (`x > 10` [Shift(1)] and `x >= 12` [Shift(2)] ALREADY
    // survived at `base`, whereas `x >= 13` [Shift(3)] was KILLED at `base`!).
    // At current working tree, test is weakened to `gate(20)` so all 3 confirm mutants survive.
    let dir = temp_crate(
        "weakened-partial-confirm",
        r#"pub struct Out(pub bool);

pub fn gate(x: i32) -> Out {
    Out(x >= 10)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t() {
        assert!(gate(12).0);
        assert!(!gate(9).0);
    }
}
"#,
    );
    let base = git(&dir, &["rev-parse", "HEAD"]);

    fs::write(
        dir.join("src/lib.rs"),
        fs::read_to_string(dir.join("src/lib.rs"))
            .unwrap()
            .replace("assert!(gate(12).0);", "assert!(gate(20).0);"),
    )
    .unwrap();

    let run = tmt(
        &dir,
        &["--since", &base, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(
        run.code, 2,
        "stderr: {}\nstdout: {}",
        run.stderr, run.stdout
    );
    let json: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_json_reconciles(&json);
    assert_eq!(json["findings"].as_array().unwrap().len(), 1, "{json:#}");
    assert_eq!(json["survivor_breakdown"]["reported"], 1, "{json:#}");
    assert_eq!(
        json["survivor_breakdown"]["preexisting_unchanged"], 2,
        "{json:#}"
    );
    // Only `x >= 13` (killed at `base`), NOT `x > 10` or `x >= 12` (which survived at `base` too),
    // should be claimed in the `[weakened]` finding!
    assert_eq!(
        json["findings"][0]["survivors"],
        serde_json::json!(["`x >= 13`"]),
        "{json:#}"
    );
}

fn assert_json_reconciles(json: &Value) {
    let run = json["mutants_run"].as_u64().unwrap();
    let killed = json["mutants_killed"].as_u64().unwrap();
    let survived = json["mutants_survived"].as_u64().unwrap();
    assert_eq!(run, killed + survived, "{json:#}");
    let sb = &json["survivor_breakdown"];
    let sb_sum = sb["reported"].as_u64().unwrap_or(0)
        + sb["suppressed"].as_u64().unwrap_or(0)
        + sb["redundant_constant"].as_u64().unwrap_or(0)
        + sb["preexisting_unchanged"].as_u64().unwrap_or(0)
        + sb["unchanged_not_compared"].as_u64().unwrap_or(0)
        + sb["unconfirmed_gap"].as_u64().unwrap_or(0);
    assert_eq!(survived, sb_sum, "{json:#}");
    if let Some(wc) = json.get("weakened_checks").filter(|v| !v.is_null()) {
        let eval = wc["evaluated"].as_u64().unwrap_or(0);
        let wc_killed = wc["killed"].as_u64().unwrap_or(0);
        let wc_weakened = wc["weakened"].as_u64().unwrap_or(0);
        let wc_suppressed = wc["suppressed"].as_u64().unwrap_or(0);
        let wc_pending = wc["pending_comparison"].as_u64().unwrap_or(0);
        assert!(eval <= run, "{json:#}");
        assert!(wc_killed <= killed && wc_killed <= eval, "{json:#}");
        assert!(killed - wc_killed <= run - eval, "{json:#}");
        let beyond_survived = eval - wc_killed;
        assert!(wc_pending <= beyond_survived, "{json:#}");
        let pre = sb["preexisting_unchanged"].as_u64().unwrap_or(0);
        let not_cmp = sb["unchanged_not_compared"].as_u64().unwrap_or(0);
        assert!(
            wc_weakened + wc_suppressed + pre + not_cmp.max(wc_pending) <= beyond_survived,
            "{json:#}"
        );
    }
}

#[test]
fn round2_external_test_module_alone_deleted_renamed_and_deleted_integration() {
    // 1. External `#[cfg(test)] mod helpers;` (`src/helpers/sub.rs`) edited ALONE without touching
    // `src/lib.rs`: weakening assertion in `src/helpers/sub.rs` must expand `beyond` on `src/lib.rs`,
    // restore `src/helpers/sub.rs`, and detect `[weakened]` (exit 2)!
    let dir = temp_crate(
        "weakened-ext-mod-alone",
        r#"pub fn gate(x: i32) -> bool {
    x >= 10
}

#[cfg(test)]
mod helpers;
"#,
    );
    fs::create_dir_all(dir.join("src/helpers")).unwrap();
    fs::write(dir.join("src/helpers/mod.rs"), "pub mod sub;\n").unwrap();
    fs::write(
        dir.join("src/helpers/sub.rs"),
        r#"#[test]
fn check_gate() {
    assert!(crate::gate(10));
    assert!(!crate::gate(9));
}
"#,
    )
    .unwrap();
    fs::create_dir_all(dir.join("tests")).unwrap();
    fs::write(
        dir.join("tests/old_it.rs"),
        "#[test]\nfn it() { assert!(weakened_ext_mod_alone::gate(15)); }\n",
    )
    .unwrap();
    git(&dir, &["add", "-A"]);
    git(
        &dir,
        &[
            "commit",
            "-q",
            "-m",
            "add nested cfg(test) module and integration test",
        ],
    );
    let base = git(&dir, &["rev-parse", "HEAD"]);

    // Edit ONLY `src/helpers/sub.rs` (`gate(10)` -> `gate(20)`), leaving `src/lib.rs` untouched!
    fs::write(
        dir.join("src/helpers/sub.rs"),
        r#"#[test]
fn check_gate() {
    assert!(crate::gate(20));
    assert!(!crate::gate(9));
}
"#,
    )
    .unwrap();
    let r_alone = tmt(
        &dir,
        &["--since", &base, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(
        r_alone.code, 2,
        "stderr: {}\nstdout: {}",
        r_alone.stderr, r_alone.stdout
    );
    let j_alone: Value = serde_json::from_str(&r_alone.stdout).unwrap();
    assert_json_reconciles(&j_alone);
    assert_eq!(j_alone["weakened_checks"]["weakened"], 1, "{j_alone:#}");
    assert_eq!(j_alone["findings"][0]["code"], "x >= 10", "{j_alone:#}");

    // 2. Rename/delete external `#[cfg(test)] mod helpers;` (`src/helpers/` deleted completely,
    // replaced by `#[cfg(test)] mod test_utils;` in `src/test_utils.rs` with weakened assertion)
    // AND delete `tests/old_it.rs`:
    // `<REV>` comparison must recreate `src/helpers/mod.rs` + `src/helpers/sub.rs`, detect
    // `[weakened]`, clean up `src/helpers/` afterwards, AND report deleted `tests/old_it.rs` in
    // `unassessed_test_changes` (even under `--no-weakened-tests`)!
    fs::remove_dir_all(dir.join("src/helpers")).unwrap();
    fs::remove_file(dir.join("tests/old_it.rs")).unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        r#"pub fn gate(x: i32) -> bool {
    x >= 10
}

#[cfg(test)]
mod test_utils;
"#,
    )
    .unwrap();
    fs::write(
        dir.join("src/test_utils.rs"),
        r#"#[test]
fn check_gate() {
    assert!(crate::gate(20));
    assert!(!crate::gate(9));
}
"#,
    )
    .unwrap();

    let r_renamed = tmt(
        &dir,
        &["--since", &base, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(
        r_renamed.code, 2,
        "stderr: {}\nstdout: {}",
        r_renamed.stderr, r_renamed.stdout
    );
    let j_renamed: Value = serde_json::from_str(&r_renamed.stdout).unwrap();
    assert_json_reconciles(&j_renamed);
    assert_eq!(j_renamed["weakened_checks"]["weakened"], 1, "{j_renamed:#}");
    assert_eq!(
        j_renamed["unassessed_test_changes"],
        serde_json::json!(["tests/old_it.rs"]),
        "{j_renamed:#}"
    );

    let r_no_weak = tmt(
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
    assert_eq!(r_no_weak.code, 0, "stderr: {}", r_no_weak.stderr);
    let j_no_weak: Value = serde_json::from_str(&r_no_weak.stdout).unwrap();
    assert_eq!(
        j_no_weak["unassessed_test_changes"],
        serde_json::json!(["tests/old_it.rs"]),
        "{j_no_weak:#}"
    );

    // 3. External `#[cfg(test)] mod helpers;` failing at `<REV>` and fixed in `src/helpers.rs` ALONE
    // (without touching `src/lib.rs`, zero production changes) must report `previous_tests_failed` (exit 3)!
    let dir_fail = temp_crate(
        "weakened-ext-mod-fail-alone",
        r#"pub fn gate(x: i32) -> bool {
    x >= 10
}

#[cfg(test)]
mod helpers;
"#,
    );
    fs::write(
        dir_fail.join("src/helpers.rs"),
        r#"#[test]
fn broken_at_rev() {
    assert!(false);
    assert!(crate::gate(20));
}
"#,
    )
    .unwrap();
    git(&dir_fail, &["add", "-A"]);
    git(&dir_fail, &["commit", "-q", "-m", "broken helper at rev"]);
    let base_fail = git(&dir_fail, &["rev-parse", "HEAD"]);

    fs::write(
        dir_fail.join("src/helpers.rs"),
        r#"#[test]
fn broken_at_rev() {
    assert!(crate::gate(20));
    assert!(!crate::gate(5));
}
"#,
    )
    .unwrap();
    let r_fail = tmt(
        &dir_fail,
        &["--since", &base_fail, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(
        r_fail.code, 3,
        "stderr: {}\nstdout: {}",
        r_fail.stderr, r_fail.stdout
    );
    let j_fail: Value = serde_json::from_str(&r_fail.stdout).unwrap();
    assert_eq!(
        j_fail["weakened_checks"]["skipped_reason"], "previous_tests_failed",
        "{j_fail:#}"
    );
}

#[test]
fn round2_mutants_skip_module_and_include_str_rs_not_treated_as_test_only() {
    let dir = temp_crate(
        "weakened-skip-and-includestr",
        r#"#[cfg_attr(any(), mutants::skip)]
pub mod generated;

#[cfg(test)]
mod helpers;

pub fn embedded_helper_source() -> &'static str {
    include_str!("helpers.rs")
}

pub fn gate(x: i32) -> bool {
    x >= 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t() {
        assert_eq!(generated::ver(), 1);
        assert!(embedded_helper_source().contains("REV_HELPER_V1"));
        assert!(gate(10));
        assert!(!gate(9));
    }
}
"#,
    );
    fs::write(dir.join("src/generated.rs"), "pub fn ver() -> i32 { 1 }\n").unwrap();
    fs::write(
        dir.join("src/helpers.rs"),
        "// REV_HELPER_V1\npub fn tag() -> i32 { 1 }\n",
    )
    .unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "base"]);
    let base = git(&dir, &["rev-parse", "HEAD"]);

    // Case 1: Change `#[mutants::skip] pub mod generated;` (`1` -> `2`) + update inline test so old
    // inline test fails on `generated::ver() == 1`. Must classify as `incompatible_previous_tests` (exit 0)!
    fs::write(dir.join("src/generated.rs"), "pub fn ver() -> i32 { 2 }\n").unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        fs::read_to_string(dir.join("src/lib.rs"))
            .unwrap()
            .replace(
                "assert_eq!(generated::ver(), 1);",
                "assert_eq!(generated::ver(), 2);",
            )
            .replace("assert!(gate(10));", "assert!(gate(20));"),
    )
    .unwrap();
    let r1 = tmt(
        &dir,
        &["--since", &base, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(r1.code, 0, "stderr: {}\nstdout: {}", r1.stderr, r1.stdout);
    let j1: Value = serde_json::from_str(&r1.stdout).unwrap();
    assert_eq!(
        j1["weakened_checks"]["skipped_reason"], "incompatible_previous_tests",
        "{j1:#}"
    );

    // Case 2: Reset `src/generated.rs`; change `src/helpers.rs` (which is `#[cfg(test)] mod helpers;`
    // AND read by production `include_str!("helpers.rs")`!) from `REV_HELPER_V1` -> `CURR_HELPER_V2`.
    // Must classify as `incompatible_previous_tests` (exit 0) AND must NOT revert `src/helpers.rs`
    // during `earlier` (if it reverted `src/helpers.rs`, old `embedded_helper_source().contains("REV_HELPER_V1")`
    // would have falsely PASSED!).
    git(&dir, &["checkout", "--", "src/generated.rs", "src/lib.rs"]);
    fs::write(
        dir.join("src/helpers.rs"),
        "// CURR_HELPER_V2\npub fn tag() -> i32 { 1 }\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        fs::read_to_string(dir.join("src/lib.rs"))
            .unwrap()
            .replace(
                "assert!(embedded_helper_source().contains(\"REV_HELPER_V1\"));",
                "assert!(embedded_helper_source().contains(\"CURR_HELPER_V2\"));",
            )
            .replace("assert!(gate(10));", "assert!(gate(20));"),
    )
    .unwrap();
    let r2 = tmt(
        &dir,
        &["--since", &base, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(r2.code, 0, "stderr: {}\nstdout: {}", r2.stderr, r2.stdout);
    let j2: Value = serde_json::from_str(&r2.stdout).unwrap();
    assert_eq!(
        j2["weakened_checks"]["skipped_reason"], "incompatible_previous_tests",
        "{j2:#}"
    );
}

#[test]
fn round2_current_exe_preserved_no_matching_prev_indeterminate_earlier_and_checkpoint_unable() {
    // 1. `current_exe()` filename must NOT start with `tmt-orig-` in any current `beyond` job
    // (across both `-j 1` and `-j 4`), AND `--include-test brand_new` must report `no_matching_previous_tests`!
    let dir = temp_crate(
        "weakened-currexe-and-unable",
        r#"pub fn first_fn(x: i32) -> bool {
    x >= 10
}

pub fn second_fn(y: i32) -> bool {
    let mut v = y + 1;
    v += 0;
    v > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_suite() {
        assert!(first_fn(10));
        assert!(!first_fn(9));
        assert!(second_fn(0));
        assert!(!second_fn(-1));
    }
}
"#,
    )
    .canonicalize()
    .unwrap();
    let unable_flag = dir.join("force_beyond_unable.flag");
    let unable_flag_str = unable_flag.to_str().unwrap();
    fs::write(
        dir.join(".gitignore"),
        "target/\nCargo.lock\ntmt.toml\nforce_beyond_unable.flag\nwork-u/\n",
    )
    .unwrap();
    git(&dir, &["add", ".gitignore"]);
    git(&dir, &["commit", "-q", "-m", "gitignore"]);
    let base = git(&dir, &["rev-parse", "HEAD"]);

    fs::write(
        dir.join("src/lib.rs"),
        format!(
            r#"pub fn first_fn(x: i32) -> bool {{
    x >= 10
}}

pub fn second_fn(y: i32) -> bool {{
    let mut v = y + 1;
    v += 0;
    v > 0
}}

#[cfg(test)]
mod tests {{
    use super::*;

    #[test]
    fn old_suite() {{
        let exe_name = std::env::current_exe()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            !exe_name.starts_with("tmt-orig-"),
            "unexpected renamed executable: {{exe_name}}"
        );
        if std::env::var_os("TMT_MUTANT").is_some()
            && std::path::Path::new({unable_flag_str:?}).is_file()
        {{
            if let Some(mark) = std::env::var_os("TMT_UNABLE") {{
                let _ = std::fs::remove_file(mark);
            }}
        }}
        assert!(first_fn(20));
        assert!(!first_fn(5));
        assert!(second_fn(100));
    }}

    #[test]
    fn brand_new_test() {{
        assert!(first_fn(20));
    }}
}}
"#
        ),
    )
    .unwrap();

    for jobs in ["1", "4"] {
        let r = tmt(
            &dir,
            &[
                "--since",
                &base,
                "-j",
                jobs,
                "--json",
                "--quiet",
                "--no-effects",
            ],
        );
        assert_eq!(r.code, 2, "jobs={jobs} stderr={}", r.stderr);
        let j: Value = serde_json::from_str(&r.stdout).unwrap();
        assert_json_reconciles(&j);
        let items: Vec<&str> = j["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["item"].as_str().unwrap())
            .collect();
        assert!(
            items.contains(&"first_fn") && items.contains(&"second_fn"),
            "jobs={jobs} items={items:?}"
        );
    }

    // 2. `--include-test brand_new_test` has 0 matching tests at `<REV>` -> `no_matching_previous_tests` (exit 0).
    let r_new = tmt(
        &dir,
        &[
            "--since",
            &base,
            "--include-test",
            "tests::brand_new_test",
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(
        r_new.code, 0,
        "stderr: {}\nstdout: {}",
        r_new.stderr, r_new.stdout
    );
    let j_new: Value = serde_json::from_str(&r_new.stdout).unwrap();
    assert_eq!(
        j_new["weakened_checks"]["skipped_reason"], "no_matching_previous_tests",
        "{j_new:#}"
    );

    // 3. Transient `Unable` in `beyond` under `--checkpoint`: must NOT freeze `Unable` in
    // `checkpoint.jsonl`, and once `force_beyond_unable.flag` is removed, resuming must re-evaluate!
    let work_u = dir.join("work-u");
    let work_u_str = work_u.to_str().unwrap();
    fs::write(&unable_flag, "1").unwrap();
    let cp_u1 = tmt(
        &dir,
        &[
            "--since",
            &base,
            "--checkpoint",
            "--work-dir",
            work_u_str,
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    let j_u1: Value = serde_json::from_str(&cp_u1.stdout).unwrap();
    assert_json_reconciles(&j_u1);
    assert!(
        j_u1["weakened_checks"]["incomplete"].as_u64().unwrap() >= 1,
        "{j_u1:#}"
    );

    fs::remove_file(&unable_flag).unwrap();
    let cp_u2 = tmt(
        &dir,
        &[
            "--since",
            &base,
            "--checkpoint",
            "--work-dir",
            work_u_str,
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(
        cp_u2.code, 2,
        "stderr: {}\nstdout: {}",
        cp_u2.stderr, cp_u2.stdout
    );
    let j_u2: Value = serde_json::from_str(&cp_u2.stdout).unwrap();
    assert_json_reconciles(&j_u2);
    assert!(j_u2["weakened_checks"]["incomplete"].is_null(), "{j_u2:#}");
    assert!(
        j_u2["weakened_checks"]["weakened"].as_u64().unwrap() >= 1,
        "{j_u2:#}"
    );

    // 4. Earlier baseline passes, then mutant run against earlier tests becomes `Unable`:
    // must record `pending_comparison >= 1`, display `pending comparison` in text/Markdown, and exit 3!
    let dir_unk = temp_crate(
        "weakened-earlier-unable",
        r#"pub fn gate(x: i32) -> bool {
    x >= 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rev_unable_on_mutant() {
        if std::env::var_os("TMT_MUTANT").is_some() {
            if let Some(mark) = std::env::var_os("TMT_UNABLE") {
                let _ = std::fs::remove_file(mark);
            }
        }
        assert!(gate(10));
        assert!(!gate(9));
    }
}
"#,
    );
    let base_unk = git(&dir_unk, &["rev-parse", "HEAD"]);
    fs::write(
        dir_unk.join("src/lib.rs"),
        r#"pub fn gate(x: i32) -> bool {
    x >= 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rev_unable_on_mutant() {
        assert!(gate(20));
        assert!(!gate(5));
    }
}
"#,
    )
    .unwrap();
    for fmt in ["text", "json", "jsonl", "markdown", "markdown-summary"] {
        let out = tmt(
            &dir_unk,
            &[
                "--since",
                &base_unk,
                "--format",
                fmt,
                "--quiet",
                "--no-effects",
            ],
        );
        assert_eq!(
            out.code, 3,
            "indeterminate earlier-test mutant run must exit 3 (fmt={fmt}):\nstderr={}\nstdout={}",
            out.stderr, out.stdout
        );
        match fmt {
            "json" => {
                let j: Value = serde_json::from_str(&out.stdout).unwrap();
                assert_json_reconciles(&j);
                assert!(
                    j["weakened_checks"]["pending_comparison"].as_u64().unwrap() >= 1,
                    "{j:#}"
                );
            }
            "jsonl" => {
                let rec: Value = serde_json::from_str(out.stdout.trim()).unwrap();
                let j = &rec["report"];
                assert_json_reconciles(j);
                assert!(
                    j["weakened_checks"]["pending_comparison"].as_u64().unwrap() >= 1,
                    "{j:#}"
                );
            }
            "text" | "markdown" | "markdown-summary" => {
                assert!(
                    out.stdout.contains("pending comparison"),
                    "fmt={fmt} missing pending comparison:\n{}",
                    out.stdout
                );
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn round3_scoped_checkpoint_unable_concat_include_skip_nested_delete_and_manifest_tests() {
    // 1. Scoped (`evaluate_jobs`) transient `Unable` under `--checkpoint`: must NOT freeze `Unable`,
    // and resuming after removing the flag must re-evaluate the scoped mutant!
    let dir_sc = temp_crate(
        "weakened-scoped-cp-unable",
        r#"pub fn f(x: i32) -> bool {
    x >= 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check() {
        assert!(f(10));
        assert!(!f(9));
    }
}
"#,
    )
    .canonicalize()
    .unwrap();
    let sc_flag = dir_sc.join("scoped_unable.flag");
    let sc_flag_str = sc_flag.to_str().unwrap();
    fs::write(
        dir_sc.join(".gitignore"),
        "target/\nCargo.lock\ntmt.toml\nscoped_unable.flag\nwork-sc/\n",
    )
    .unwrap();
    git(&dir_sc, &["add", ".gitignore"]);
    git(&dir_sc, &["commit", "-q", "-m", "gitignore"]);
    let base_sc = git(&dir_sc, &["rev-parse", "HEAD"]);
    fs::write(
        dir_sc.join("src/lib.rs"),
        format!(
            r#"pub fn f(x: i32) -> bool {{
    x >= 12
}}

#[cfg(test)]
mod tests {{
    use super::*;

    #[test]
    fn check() {{
        if std::env::var_os("TMT_MUTANT").is_some()
            && std::path::Path::new({sc_flag_str:?}).is_file()
        {{
            if let Some(mark) = std::env::var_os("TMT_UNABLE") {{
                let _ = std::fs::remove_file(mark);
            }}
        }}
        assert!(f(12));
        assert!(!f(11));
    }}
}}
"#
        ),
    )
    .unwrap();
    let work_sc = dir_sc.join("work-sc");
    let work_sc_str = work_sc.to_str().unwrap();
    fs::write(&sc_flag, "1").unwrap();
    let sc1 = tmt(
        &dir_sc,
        &[
            "--since",
            &base_sc,
            "--no-weakened-tests",
            "--checkpoint",
            "--work-dir",
            work_sc_str,
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    let j_sc1: Value = serde_json::from_str(&sc1.stdout).unwrap();
    assert!(
        j_sc1["mutants_not_evaluated"].as_u64().unwrap() >= 1,
        "{j_sc1:#}"
    );

    fs::remove_file(&sc_flag).unwrap();
    let sc2 = tmt(
        &dir_sc,
        &[
            "--since",
            &base_sc,
            "--no-weakened-tests",
            "--checkpoint",
            "--work-dir",
            work_sc_str,
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(
        sc2.code, 0,
        "stderr: {}\nstdout: {}",
        sc2.stderr, sc2.stdout
    );
    let j_sc2: Value = serde_json::from_str(&sc2.stdout).unwrap();
    assert_eq!(j_sc2["mutants_not_evaluated"], 0, "{j_sc2:#}");

    // 2. `include_str!(concat!("helpers", ".rs"))` in production code sharing `#[cfg(test)] mod helpers;`
    // AND `#[cfg_attr(any(), mutants::skip)] mod generated;` whose nested `#[cfg(test)] mod sub;`
    // directory (`src/generated/sub.rs`) is deleted while current test asserts `!Path::new("src/generated").exists()`!
    let dir_m = temp_crate(
        "weakened-concat-and-skip-sub",
        r#"#[cfg_attr(any(), mutants::skip)]
pub mod generated;

#[cfg(test)]
mod helpers;

pub fn embedded() -> &'static str {
    include_str!(concat!("helpers", ".rs"))
}

pub fn first_gate(x: i32) -> bool {
    x >= 10
}

pub fn second_gate(y: i32) -> bool {
    let mut v = y + 1;
    v += 0;
    v > 0
}
"#,
    );
    fs::create_dir_all(dir_m.join("src/generated")).unwrap();
    fs::write(
        dir_m.join("src/generated.rs"),
        "pub fn ok() -> bool { true }\n#[cfg(test)]\nmod sub;\n",
    )
    .unwrap();
    fs::write(
        dir_m.join("src/generated/sub.rs"),
        r#"#[test]
fn old_gen_test() {
    assert!(crate::first_gate(10));
    assert!(!crate::first_gate(9));
    assert!(crate::second_gate(0));
    assert!(!crate::second_gate(-1));
}
"#,
    )
    .unwrap();
    fs::write(dir_m.join("src/helpers.rs"), "// V1\n").unwrap();
    git(&dir_m, &["add", "-A"]);
    git(&dir_m, &["commit", "-q", "-m", "base"]);
    let base_m = git(&dir_m, &["rev-parse", "HEAD"]);

    // 2a: Delete `#[cfg(test)] mod sub;` from `src/generated.rs` AND delete `src/generated/` directory,
    // replacing with a weaker inline test in `src/lib.rs` that ALSO asserts `!Path::new("src/generated").exists()`!
    fs::remove_dir_all(dir_m.join("src/generated")).unwrap();
    fs::write(
        dir_m.join("src/generated.rs"),
        "pub fn ok() -> bool { true }\n",
    )
    .unwrap();
    fs::write(
        dir_m.join("src/lib.rs"),
        r#"#[cfg_attr(any(), mutants::skip)]
pub mod generated;

#[cfg(test)]
mod helpers;

pub fn embedded() -> &'static str {
    include_str!(concat!("helpers", ".rs"))
}

pub fn first_gate(x: i32) -> bool {
    x >= 10
}

pub fn second_gate(y: i32) -> bool {
    let mut v = y + 1;
    v += 0;
    v > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weaker_now() {
        assert!(
            !std::path::Path::new("src/generated").exists(),
            "temporary directory from earlier build leaked into current test!"
        );
        assert_eq!(embedded().trim(), "// V1");
        assert!(first_gate(20));
        assert!(!first_gate(5));
        assert!(second_gate(100));
    }
}
"#,
    )
    .unwrap();
    let r_m1 = tmt(
        &dir_m,
        &[
            "--since",
            &base_m,
            "-j",
            "1",
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(
        r_m1.code, 2,
        "stderr: {}\nstdout: {}",
        r_m1.stderr, r_m1.stdout
    );
    let j_m1: Value = serde_json::from_str(&r_m1.stdout).unwrap();
    assert_json_reconciles(&j_m1);
    let items_m1: Vec<&str> = j_m1["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["item"].as_str().unwrap())
        .collect();
    assert!(
        items_m1.contains(&"first_gate") && items_m1.contains(&"second_gate"),
        "expected weakened findings from restored skip-module child test, got {items_m1:?}:\n{j_m1:#}"
    );

    // 2b: Modify `src/helpers.rs` (`// V1` -> `// V2` via `include_str!(concat!("helpers", ".rs"))`):
    // must classify as `incompatible_previous_tests` (exit 0) when `<REV>` test asserted `// V1`!
    git(&dir_m, &["checkout", "--", "."]);
    fs::write(
        dir_m.join("src/generated/sub.rs"),
        r#"#[test]
fn old_gen_test() {
    assert_eq!(crate::embedded().trim(), "// V1");
    assert!(crate::first_gate(10));
    assert!(!crate::first_gate(9));
}
"#,
    )
    .unwrap();
    git(&dir_m, &["add", "-A"]);
    git(&dir_m, &["commit", "-q", "-m", "assert V1 in rev"]);
    let base_m2 = git(&dir_m, &["rev-parse", "HEAD"]);
    fs::write(dir_m.join("src/helpers.rs"), "// V2\n").unwrap();
    fs::write(
        dir_m.join("src/generated/sub.rs"),
        r#"#[test]
fn old_gen_test() {
    assert_eq!(crate::embedded().trim(), "// V2");
    assert!(crate::first_gate(20));
    assert!(!crate::first_gate(5));
}
"#,
    )
    .unwrap();
    let r_m2 = tmt(
        &dir_m,
        &["--since", &base_m2, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(
        r_m2.code, 0,
        "stderr: {}\nstdout: {}",
        r_m2.stderr, r_m2.stdout
    );
    let j_m2: Value = serde_json::from_str(&r_m2.stdout).unwrap();
    assert_eq!(
        j_m2["weakened_checks"]["skipped_reason"], "incompatible_previous_tests",
        "{j_m2:#}"
    );

    // 3. `Cargo.toml` simultaneously deleting explicit `[[test]] path = "checks/old.rs"` AND
    // respecting `autotests = false` on unregistered `tests/unregistered.rs`!
    let dir_t = Path::new(env!("CARGO_TARGET_TMPDIR")).join("weakened-manifest-tests");
    let _ = fs::remove_dir_all(&dir_t);
    fs::create_dir_all(dir_t.join("src")).unwrap();
    fs::create_dir_all(dir_t.join("checks")).unwrap();
    fs::create_dir_all(dir_t.join("tests")).unwrap();
    fs::write(
        dir_t.join("Cargo.toml"),
        r#"[package]
name = "weakened-manifest-tests"
version = "0.1.0"
edition = "2021"
autotests = false

[[test]]
name = "explicit_old"
path = "checks/old.rs"
"#,
    )
    .unwrap();
    fs::write(dir_t.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    fs::write(
        dir_t.join("src/lib.rs"),
        "pub fn f(x: i32) -> bool { x >= 10 }\n#[test]\nfn u() { assert!(f(10)); assert!(!f(9)); }\n",
    )
    .unwrap();
    fs::write(
        dir_t.join("checks/old.rs"),
        "#[test]\nfn it() { assert!(weakened_manifest_tests::f(10)); }\n",
    )
    .unwrap();
    fs::write(
        dir_t.join("tests/unregistered.rs"),
        "// not a test target because autotests = false\n",
    )
    .unwrap();
    git(&dir_t, &["init", "-q"]);
    git(&dir_t, &["config", "user.name", "Test"]);
    git(&dir_t, &["config", "user.email", "test@example.com"]);
    git(&dir_t, &["add", "-A"]);
    git(&dir_t, &["commit", "-q", "-m", "base"]);
    let base_t = git(&dir_t, &["rev-parse", "HEAD"]);

    // Delete `[[test]]` from `Cargo.toml`, delete `checks/old.rs`, AND delete `tests/unregistered.rs`!
    fs::write(
        dir_t.join("Cargo.toml"),
        r#"[package]
name = "weakened-manifest-tests"
version = "0.1.0"
edition = "2021"
autotests = false
"#,
    )
    .unwrap();
    fs::remove_file(dir_t.join("checks/old.rs")).unwrap();
    fs::remove_file(dir_t.join("tests/unregistered.rs")).unwrap();
    let r_t = tmt(
        &dir_t,
        &["--since", &base_t, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(
        r_t.code, 0,
        "stderr: {}\nstdout: {}",
        r_t.stderr, r_t.stdout
    );
    let j_t: Value = serde_json::from_str(&r_t.stdout).unwrap();
    assert_eq!(
        j_t["unassessed_test_changes"],
        serde_json::json!(["checks/old.rs"]),
        "{j_t:#}"
    );
}

#[test]
fn round4_colocated_scoped_vs_weakened_format_include_str_expr_include_and_build_rs() {
    // 1. Co-located scoped comparison (`x << 1 >=\n 12`) and unchanged `beyond` shift (`x << 1`)
    // starting at the exact same `(line, column)`: must report 1 scoped finding + 1 weakened
    // finding without confusing them or failing `counts_reconcile()`!
    let dir_coloc = temp_crate(
        "weakened-colocated-loc",
        r#"pub fn shifted_gate(x: i32) -> bool {
    x << 1 >=
        10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check() {
        assert!(shifted_gate(6));
        assert!(!shifted_gate(4));
    }
}
"#,
    );
    let base_coloc = git(&dir_coloc, &["rev-parse", "HEAD"]);
    // Change ONLY line 3 (`10` -> `12`) and weaken test (`6, 4` -> `100, 0`):
    // `x << 1` on line 2 is `beyond` (weakened!), while `x << 1 >= 12` spans line 3 (`scoped`!).
    fs::write(
        dir_coloc.join("src/lib.rs"),
        r#"pub fn shifted_gate(x: i32) -> bool {
    x << 1 >=
        12
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check() {
        assert!(shifted_gate(100));
        assert!(!shifted_gate(0));
    }
}
"#,
    )
    .unwrap();
    let r_coloc = tmt(
        &dir_coloc,
        &["--since", &base_coloc, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(
        r_coloc.code, 2,
        "stderr: {}\nstdout: {}",
        r_coloc.stderr, r_coloc.stdout
    );
    let j_coloc: Value = serde_json::from_str(&r_coloc.stdout).unwrap();
    assert_json_reconciles(&j_coloc);
    assert_eq!(j_coloc["weakened_checks"]["weakened"], 1, "{j_coloc:#}");
    assert_eq!(
        j_coloc["weakened"].as_array().unwrap().len(),
        1,
        "{j_coloc:#}"
    );
    assert_eq!(j_coloc["weakened"][0]["code"], "x << 1", "{j_coloc:#}");

    // 2. `format!("{}", include_str!("helpers.rs"))` (nested inside an outer macro!) +
    // block-expression `include!("expr_checks.rs")` + `build.rs` generating an `OUT_DIR` fixture
    // derived from current `src/lib.rs`!
    let dir_b = temp_crate(
        "weakened-nested-macro-and-buildrs",
        r#"#[cfg(test)]
mod helpers;

pub fn formatted_banner() -> String {
    format!("banner={}", include_str!("helpers.rs").trim())
}

pub fn first_gate(x: i32) -> bool {
    x >= 10
}

pub fn second_gate(y: i32) -> bool {
    let mut v = y + 1;
    v += 0;
    v > 0
}

// GEN_EPOCH=V1
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t() {
        let out_epoch = std::fs::read_to_string(concat!(env!("OUT_DIR"), "/epoch.txt")).unwrap();
        assert_eq!(out_epoch.trim(), "V1");
        include!("expr_checks.rs");
    }
}
"#,
    );
    fs::write(
        dir_b.join("build.rs"),
        r#"fn main() {
    println!("cargo:rerun-if-changed=src/lib.rs");
    let lib = std::fs::read_to_string("src/lib.rs").unwrap();
    let epoch = if lib.contains("GEN_EPOCH=V2") { "V2" } else { "V1" };
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/epoch.txt"), epoch).unwrap();
}
"#,
    )
    .unwrap();
    fs::write(dir_b.join("src/helpers.rs"), "// HELPER_V1\n").unwrap();
    fs::write(
        dir_b.join("src/expr_checks.rs"),
        "{\n    assert!(first_gate(10));\n    assert!(!first_gate(9));\n    assert!(second_gate(0));\n    assert!(!second_gate(-1));\n}\n",
    )
    .unwrap();
    git(&dir_b, &["add", "-A"]);
    git(&dir_b, &["commit", "-q", "-m", "base"]);
    let base_b = git(&dir_b, &["rev-parse", "HEAD"]);

    // 2a: Edit ONLY block-expression `src/expr_checks.rs` (weakening both gates) AND update
    // `GEN_EPOCH=V2` + `out_epoch == "V2"` in `src/lib.rs`? Wait: first test `expr_checks.rs` ALONE
    // (keeping `GEN_EPOCH=V1` so `<REV>` tests pass!) to prove expression `include!` triggers audit!
    fs::write(
        dir_b.join("src/expr_checks.rs"),
        "{\n    assert!(first_gate(20));\n    assert!(!first_gate(5));\n    assert!(second_gate(100));\n}\n",
    )
    .unwrap();
    let r_expr = tmt(
        &dir_b,
        &[
            "--since",
            &base_b,
            "-j",
            "1",
            "--json",
            "--quiet",
            "--no-effects",
        ],
    );
    assert_eq!(
        r_expr.code, 2,
        "stderr: {}\nstdout: {}",
        r_expr.stderr, r_expr.stdout
    );
    let j_expr: Value = serde_json::from_str(&r_expr.stdout).unwrap();
    assert_json_reconciles(&j_expr);
    let items_expr: Vec<&str> = j_expr["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["item"].as_str().unwrap())
        .collect();
    assert!(
        items_expr.contains(&"first_gate") && items_expr.contains(&"second_gate"),
        "expected both weakened functions via expression include! and build.rs, got {items_expr:?}:\n{j_expr:#}"
    );

    // 2b: Test `format!("{}", include_str!("helpers.rs"))`: `<REV>` test asserts `HELPER_V1`,
    // then `helpers.rs` changes to `HELPER_V2` — must NOT rewind `helpers.rs` during `<REV>` build
    // and must classify as `incompatible_previous_tests` (exit 0)!
    git(&dir_b, &["checkout", "--", "."]);
    fs::write(
        dir_b.join("src/expr_checks.rs"),
        "{\n    assert!(formatted_banner().contains(\"HELPER_V1\"));\n    assert!(first_gate(10));\n    assert!(!first_gate(9));\n}\n",
    )
    .unwrap();
    git(&dir_b, &["add", "-A"]);
    git(&dir_b, &["commit", "-q", "-m", "assert HELPER_V1"]);
    let base_b2 = git(&dir_b, &["rev-parse", "HEAD"]);
    fs::write(dir_b.join("src/helpers.rs"), "// HELPER_V2\n").unwrap();
    fs::write(
        dir_b.join("src/expr_checks.rs"),
        "{\n    assert!(formatted_banner().contains(\"HELPER_V2\"));\n    assert!(first_gate(20));\n    assert!(!first_gate(5));\n}\n",
    )
    .unwrap();
    let r_fmt = tmt(
        &dir_b,
        &["--since", &base_b2, "--json", "--quiet", "--no-effects"],
    );
    assert_eq!(
        r_fmt.code, 0,
        "stderr: {}\nstdout: {}",
        r_fmt.stderr, r_fmt.stdout
    );
    let j_fmt: Value = serde_json::from_str(&r_fmt.stdout).unwrap();
    assert_eq!(
        j_fmt["weakened_checks"]["skipped_reason"], "incompatible_previous_tests",
        "{j_fmt:#}"
    );
}

#[test]
fn weakened_tests_changed_fns_narrows_to_changed_test_and_falls_back_on_helper_edit() {
    let dir = temp_crate(
        "weakened-changed-fns",
        r#"pub fn alpha(x: i32) -> bool {
    x >= 10
}

pub fn beta(x: i32) -> bool {
    x >= 20
}

#[cfg(test)]
mod tests {
    use super::*;

    fn helper_bias() -> i32 {
        0
    }

    #[test]
    fn test_alpha() {
        assert!(alpha(10 + helper_bias()));
        assert!(!alpha(9));
    }

    #[test]
    fn test_beta() {
        assert!(beta(20 + helper_bias()));
        assert!(!beta(19));
    }
}
"#,
    );
    let base = git(&dir, &["rev-parse", "HEAD"]);

    // Edit only `test_alpha`'s body: weaken `alpha(10)` -> `alpha(15)`.
    fs::write(
        dir.join("src/lib.rs"),
        r#"pub fn alpha(x: i32) -> bool {
    x >= 10
}

pub fn beta(x: i32) -> bool {
    x >= 20
}

#[cfg(test)]
mod tests {
    use super::*;

    fn helper_bias() -> i32 {
        0
    }

    #[test]
    fn test_alpha() {
        assert!(alpha(15 + helper_bias()));
        assert!(!alpha(9));
    }

    #[test]
    fn test_beta() {
        assert!(beta(20 + helper_bias()));
        assert!(!beta(19));
    }
}
"#,
    )
    .unwrap();

    let narrowed = tmt(
        &dir,
        &[
            "--since",
            &base,
            "--weakened-tests=changed-fns",
            "--json",
            "--no-effects",
        ],
    );
    assert_eq!(
        narrowed.code, 2,
        "stderr: {}\nstdout: {}",
        narrowed.stderr, narrowed.stdout
    );
    let j_narrow: Value = serde_json::from_str(&narrowed.stdout).unwrap();
    assert_eq!(
        j_narrow["weakened_checks"]["narrowed_to_changed_fns"], true,
        "{j_narrow:#}"
    );
    assert_eq!(j_narrow["weakened_checks"]["weakened"], 1, "{j_narrow:#}");
    assert_eq!(
        j_narrow["analysis"]["weakened_tests_mode"], "changed-fns",
        "{j_narrow:#}"
    );

    let all = tmt(
        &dir,
        &[
            "--since",
            &base,
            "--weakened-tests=all",
            "--json",
            "--no-effects",
        ],
    );
    assert_eq!(
        all.code, 2,
        "stderr: {}\nstdout: {}",
        all.stderr, all.stdout
    );
    let j_all: Value = serde_json::from_str(&all.stdout).unwrap();
    assert!(
        j_narrow["weakened_checks"]["sites"].as_u64().unwrap()
            < j_all["weakened_checks"]["sites"].as_u64().unwrap(),
        "narrowed should check fewer unchanged sites than all:\nnarrow={j_narrow:#}\nall={j_all:#}"
    );
    assert!(
        j_narrow["weakened_checks"]["evaluated"].as_u64().unwrap()
            < j_all["weakened_checks"]["evaluated"].as_u64().unwrap(),
        "narrowed should evaluate fewer mutants than all:\nnarrow={j_narrow:#}\nall={j_all:#}"
    );

    // Now also touch `helper_bias` (outside test fn bodies): `--weakened-tests=changed-fns`
    // must warn and fall back safely to checking all unchanged-line sites.
    fs::write(
        dir.join("src/lib.rs"),
        r#"pub fn alpha(x: i32) -> bool {
    x >= 10
}

pub fn beta(x: i32) -> bool {
    x >= 20
}

#[cfg(test)]
mod tests {
    use super::*;

    fn helper_bias() -> i32 {
        5
    }

    #[test]
    fn test_alpha() {
        assert!(alpha(10 + helper_bias()));
        assert!(!alpha(9));
    }

    #[test]
    fn test_beta() {
        assert!(beta(20 + helper_bias()));
        assert!(!beta(19));
    }
}
"#,
    )
    .unwrap();

    let fallback = tmt(
        &dir,
        &[
            "--since",
            &base,
            "--weakened-tests=changed-fns",
            "--json",
            "--no-effects",
        ],
    );
    assert_eq!(
        fallback.code, 2,
        "stderr: {}\nstdout: {}",
        fallback.stderr, fallback.stdout
    );
    assert!(
        fallback.stderr.contains("could not narrow"),
        "expected fallback warning in stderr, got:\n{}",
        fallback.stderr
    );
    let j_fb: Value = serde_json::from_str(&fallback.stdout).unwrap();
    assert!(
        j_fb["weakened_checks"]["narrowed_to_changed_fns"].is_null(),
        "{j_fb:#}"
    );
    assert_eq!(j_fb["weakened_checks"]["weakened"], 2, "{j_fb:#}");
}

#[test]
fn weakened_tests_max_weakened_mutants_caps_and_warns_without_exit_3() {
    let dir = temp_crate(
        "weakened-capped",
        r#"pub fn f1(x: i32) -> bool { x >= 10 }
pub fn f2(x: i32) -> bool { x >= 20 }
pub fn f3(x: i32) -> bool { x >= 30 }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_pass() {
        assert!(f1(10) && !f1(9));
        assert!(f2(20) && !f2(19));
        assert!(f3(30) && !f3(29));
    }
}
"#,
    );
    let base = git(&dir, &["rev-parse", "HEAD"]);
    fs::write(
        dir.join("src/lib.rs"),
        r#"pub fn f1(x: i32) -> bool { x >= 10 }
pub fn f2(x: i32) -> bool { x >= 20 }
pub fn f3(x: i32) -> bool { x >= 30 }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_pass() {
        let _note = 1;
        assert!(f1(10) && !f1(9));
        assert!(f2(20) && !f2(19));
        assert!(f3(30) && !f3(29));
    }
}
"#,
    )
    .unwrap();

    let capped = tmt(
        &dir,
        &[
            "--since",
            &base,
            "--max-weakened-mutants",
            "1",
            "--json",
            "--no-effects",
        ],
    );
    assert_eq!(
        capped.code, 0,
        "capped run with no gaps must exit 0 (not 3), stderr:\n{}\nstdout:\n{}",
        capped.stderr, capped.stdout
    );
    assert!(
        capped.stderr.contains("capping at 1"),
        "expected cap warning in stderr, got:\n{}",
        capped.stderr
    );
    let j: Value = serde_json::from_str(&capped.stdout).unwrap();
    assert_eq!(j["weakened_checks"]["skipped_reason"], "capped", "{j:#}");
    assert_eq!(j["weakened_checks"]["evaluated"], 1, "{j:#}");
    assert!(
        j["weakened_checks"]["not_evaluated"].as_u64().unwrap() >= 1,
        "{j:#}"
    );
    assert_eq!(j["evaluation"], "partial", "{j:#}");
    assert_eq!(j["analysis"]["max_weakened_mutants"], 1, "{j:#}");
}

#[cfg(unix)]
#[test]
fn weakened_tests_sigterm_mid_beyond_writes_partial_json_with_scoped_results() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let dir = temp_crate(
        "weakened-sigterm-partial",
        r#"pub fn changed_fn(x: i32) -> bool {
    x >= 10
}

pub fn slow_unchanged_1(x: i32) -> bool {
    x >= 20
}

pub fn slow_unchanged_2(x: i32) -> bool {
    x >= 30
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_changed() {
        assert!(changed_fn(10));
        assert!(!changed_fn(0));
    }

    #[test]
    fn test_slow_unchanged() {
        std::thread::sleep(std::time::Duration::from_millis(350));
        assert!(slow_unchanged_1(20) && !slow_unchanged_1(19));
        assert!(slow_unchanged_2(30) && !slow_unchanged_2(29));
    }
}
"#,
    );
    let base = git(&dir, &["rev-parse", "HEAD"]);
    // Introduce a scoped gap in `changed_fn` (now `x >= 5`, tested only at 10 and 9)
    // and touch `test_slow_unchanged` so unchanged-line weakened checks run after scoped.
    fs::write(
        dir.join("src/lib.rs"),
        r#"pub fn changed_fn(x: i32) -> bool {
    x >= 5
}

pub fn slow_unchanged_1(x: i32) -> bool {
    x >= 20
}

pub fn slow_unchanged_2(x: i32) -> bool {
    x >= 30
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_changed() {
        assert!(changed_fn(10));
        assert!(!changed_fn(0));
    }

    #[test]
    fn test_slow_unchanged() {
        let _touched = 1;
        std::thread::sleep(std::time::Duration::from_millis(350));
        assert!(slow_unchanged_1(20) && !slow_unchanged_1(19));
        assert!(slow_unchanged_2(30) && !slow_unchanged_2(29));
    }
}
"#,
    )
    .unwrap();

    let json_out = dir.join("partial-out.json");
    let mut child = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&dir)
        .args([
            "--since",
            &base,
            "--json",
            "--no-effects",
            "--json-out",
            json_out.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let pid = child.id();
    let stderr = child.stderr.take().unwrap();
    let reader = BufReader::new(stderr);
    let mut stderr_lines = Vec::new();
    let mut signaled = false;
    let deadline = Instant::now() + Duration::from_secs(120);
    for line in reader.lines() {
        let line = line.unwrap();
        let should_signal = !signaled
            && (line.contains("unchanged mutant(s) against current tests")
                || line.contains("weakened-test checks:"));
        stderr_lines.push(line);
        if should_signal {
            let status = Command::new("/bin/kill")
                .args(["-TERM", &pid.to_string()])
                .status()
                .unwrap();
            assert!(status.success(), "kill -TERM failed");
            signaled = true;
            continue;
        }
        if !signaled {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for weakened-test phase; stderr:\n{}",
                stderr_lines.join("\n")
            );
        }
    }
    assert!(
        signaled,
        "never saw weakened-test phase start; stderr:\n{}",
        stderr_lines.join("\n")
    );

    let output = child.wait_with_output().unwrap();
    let code = output.status.code().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        code,
        143,
        "expected SIGTERM exit 143, got {code}; stderr:\n{}\nstdout:\n{stdout}",
        stderr_lines.join("\n")
    );
    assert!(
        !stdout.trim().is_empty(),
        "stdout JSON must not be empty after SIGTERM during weakened-test checks"
    );
    let j: Value = serde_json::from_str(&stdout).expect("valid partial JSON on stdout");
    assert_eq!(j["interrupted"], true, "{j:#}");
    assert!(
        j["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["item"] == "changed_fn"),
        "scoped finding from `changed_fn` must be preserved in partial JSON:\n{j:#}"
    );
    let file_json = fs::read_to_string(&json_out).expect("--json-out file written");
    assert!(
        !file_json.trim().is_empty(),
        "--json-out must not be 0 bytes"
    );
    let j_file: Value = serde_json::from_str(&file_json).expect("valid partial JSON in --json-out");
    assert_eq!(j_file["interrupted"], true, "{j_file:#}");
    assert_eq!(j_file["findings"], j["findings"], "{j_file:#}");
}

fn deleted_boundary_calls(name: &str, unrelated: usize) -> Value {
    let mut src = String::from("pub fn eligible(age: i32) -> bool { age >= 18 }\n");
    let mut checks = String::new();
    for i in 0..unrelated {
        src.push_str(&format!("pub fn other_{i}(x: i32) -> bool {{ x >= 10 }}\n"));
        checks.push_str(&format!(
            "    assert!(other_{i}(10));\n    assert!(!other_{i}(9));\n"
        ));
    }
    src.push_str("#[test]\nfn smoke() {\n    assert!(eligible(40));\n    assert!(!eligible(3));\n");
    src.push_str(&checks);
    src.push_str("}\n#[test]\nfn boundary() {\n");
    let calls = "    assert!(eligible(18));\n    assert!(!eligible(17));\n";
    let dir = temp_crate(name, &format!("{src}{calls}}}\n"));
    fs::write(dir.join("src/lib.rs"), format!("{src}}}\n")).unwrap();

    let run = tmt(&dir, &["--since", "HEAD", "--json", "--no-effects"]);
    assert_eq!(run.code, 2, "{}\n{}", run.stderr, run.stdout);
    let j: Value = serde_json::from_str(&run.stdout).unwrap();
    assert!(
        j["weakened_checks"]["weakened"].as_u64().unwrap() >= 1,
        "{j:#}"
    );
    assert!(
        j["weakened_checks"]["narrowed_to_changed_fns"].is_null(),
        "{j:#}"
    );
    j
}

#[test]
fn weakened_tests_auto_detects_deleted_boundary_calls_in_large_crate() {
    let j = deleted_boundary_calls("weakened-auto-large", 40);
    assert_eq!(j["weakened_checks"]["evaluated"], 200, "{j:#}");
    assert_eq!(j["weakened_checks"]["skipped_reason"], "capped", "{j:#}");
    assert_eq!(j["evaluation"], "partial", "{j:#}");
}

#[test]
fn weakened_tests_auto_within_cap_runs_all_and_detects_deleted_call() {
    let j = deleted_boundary_calls("weakened-auto-within-cap", 16);
    let wc = &j["weakened_checks"];
    assert!(
        (100..=200).contains(&wc["evaluated"].as_u64().unwrap()),
        "{j:#}"
    );
    assert!(wc["skipped_reason"].is_null(), "{j:#}");
    assert!(wc["not_evaluated"].is_null(), "{j:#}");
    assert!(j["evaluation"].is_null(), "{j:#}");
}

#[test]
fn weakened_tests_changed_fns_zero_targets_runs_no_dropped_beyond_mutants() {
    // An opaque return type leaves the comparison as the only probe site.
    let src = r#"pub fn untouched_prod(x: i32) -> impl Into<bool> {
    x >= 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prod() {
        let yes: bool = untouched_prod(10).into();
        let no: bool = untouched_prod(9).into();
        assert!(yes && !no);
    }

    #[test]
    fn test_pure_local() {
        assert_eq!(1 + 1, 2);
    }
}
"#;
    let dir = temp_crate("weakened-changed-fns-zero", src);
    let base = git(&dir, &["rev-parse", "HEAD"]);
    fs::write(dir.join("src/lib.rs"), src.replace("1 + 1, 2", "2 + 2, 4")).unwrap();

    let baseline = dir.join("known.json");
    let entry = serde_json::json!({
        "id": "input_gap|src/lib.rs|untouched_prod|x >= 10|0",
        "package": "weakened-changed-fns-zero",
        "file": "src/lib.rs",
        "line": 2,
        "reason": "keep during incomplete evaluation"
    });
    fs::write(
        &baseline,
        serde_json::json!({"version": 3, "findings": [entry]}).to_string(),
    )
    .unwrap();
    let args = [
        "--since",
        &base,
        "--weakened-tests=changed-fns",
        "--no-effects",
    ];
    let run = tmt(
        &dir,
        &[
            &args[..],
            &["--json", "--write-baseline", baseline.to_str().unwrap()],
        ]
        .concat(),
    );
    assert_eq!(run.code, 0, "{}\n{}", run.stderr, run.stdout);
    let j: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(
        j["mutants_run"], 0,
        "dropped beyond mutants must not run:\n{j:#}"
    );
    assert_eq!(
        j["sites"], 0,
        "dropped unchanged sites must not count as scoped sites:\n{j:#}"
    );
    assert_eq!(j["weakened_checks"]["sites"], 0, "{j:#}");
    assert_eq!(j["weakened_checks"]["evaluated"], 0, "{j:#}");
    assert_eq!(
        j["weakened_checks"]["narrowed_to_changed_fns"], true,
        "{j:#}"
    );
    assert_eq!(j["evaluation"], "partial", "{j:#}");
    assert_eq!(j["weakened_checks"]["narrowed_out_sites"], 1, "{j:#}");
    assert!(
        j["weakened_checks"]["narrowed_out_mutants"]
            .as_u64()
            .unwrap()
            > 0,
        "{j:#}"
    );
    let written: Value = serde_json::from_slice(&fs::read(baseline).unwrap()).unwrap();
    assert_eq!(written["findings"][0]["id"], entry["id"]);
    assert_eq!(written["findings"][0]["reason"], entry["reason"]);
    for format in ["text", "markdown"] {
        let run = tmt(&dir, &[&args[..], &["--format", format]].concat());
        assert_eq!(run.code, 0, "{}", run.stderr);
        let output = run.stdout.to_lowercase();
        assert!(!output.contains("no mutation sites"), "{output}");
        assert!(
            output.contains("partial") && output.contains("excluded"),
            "{output}"
        );
    }
}

#[test]
fn changed_fns_excludes_ranges_that_cannot_be_evaluated_before_scheduling() {
    // At u8::MAX a range cannot be extended by one, so it has no runnable job.
    let src = r#"pub fn span(end: u8) -> usize {
    let mut count = 0;
    for _ in 0..end {
        count += 1;
    }
    count
}
pub fn gate(n: i32) -> bool { n >= 10 }
#[test]
fn untouched() {
    assert_eq!(span(u8::MAX), 255);
    assert!(gate(10));
}
#[test]
fn edited() {
    assert_eq!(1 + 1, 2);
}
"#;
    let dir = temp_crate("weakened-range-excluded", src);
    fs::write(dir.join("src/lib.rs"), src.replace("1 + 1, 2", "2 + 2, 4")).unwrap();
    let check = |mode| {
        let run = tmt(&dir, &["--since", "HEAD", "--json", "--no-effects", mode]);
        let j: Value = serde_json::from_str(&run.stdout).unwrap();
        assert_eq!(run.code, 0, "{}\n{j:#}", run.stderr);
        j
    };
    let all = check("--weakened-tests=all");
    assert_eq!(all["mutants_not_evaluated"], 1, "{all:#}");
    let all_mutants =
        all["mutants_run"].as_u64().unwrap() + all["mutants_not_evaluated"].as_u64().unwrap();
    let narrowed = check("--weakened-tests=changed-fns");
    assert_eq!(narrowed["mutants_not_evaluated"], 0, "{narrowed:#}");
    assert_eq!(narrowed["evaluation"], "partial", "{narrowed:#}");
    assert_eq!(
        narrowed["weakened_checks"]["narrowed_out_mutants"], all_mutants,
        "narrowed_out_mutants must include both runnable and pre-job NotEvaluated mutants:\n{narrowed:#}"
    );
}

#[test]
fn changed_fns_narrows_when_only_beyond_candidate_is_pre_job_not_evaluated() {
    let src = r#"pub fn span(end: u8) -> usize {
    let mut count = 0;
    for _ in 0..end {
        count += 1;
    }
    count
}
#[test]
fn untouched() {
    assert_eq!(span(u8::MAX), 255);
}
#[test]
fn edited() {
    assert_eq!(1 + 1, 2);
}
"#;
    let dir = temp_crate("weakened-only-not-eval", src);
    fs::write(dir.join("src/lib.rs"), src.replace("1 + 1, 2", "2 + 2, 4")).unwrap();
    let run = tmt(
        &dir,
        &[
            "--since",
            "HEAD",
            "--json",
            "--no-effects",
            "--weakened-tests=changed-fns",
        ],
    );
    let j: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(run.code, 0, "{}\n{j:#}", run.stderr);
    assert_eq!(j["evaluation"], "partial", "{j:#}");
    assert_eq!(j["mutants_not_evaluated"], 0, "{j:#}");
    assert_eq!(
        j["weakened_checks"]["narrowed_to_changed_fns"], true,
        "{j:#}"
    );
    assert!(
        j["weakened_checks"]["narrowed_out_sites"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "{j:#}"
    );
    assert!(
        j["weakened_checks"]["narrowed_out_mutants"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "{j:#}"
    );
}

#[test]
fn changed_fns_zero_mutants_stays_partial_with_disabled_beyond_probe_and_siteless_match() {
    // Path A: unchanged function returning a non-Default type produces a disabled Body probe.
    let src_a = r#"pub struct Money(pub u32);
pub fn make(v: u32) -> Money { Money(v) }
pub fn gate(x: i32) -> bool { x >= 10 }
#[test]
fn untouched() {
    assert_eq!(make(5).0, 5);
    assert!(gate(10));
    assert!(!gate(9));
}
#[test]
fn edited() {
    assert_eq!(1 + 1, 2);
}
"#;
    let dir_a = temp_crate("weakened-path-a", src_a);
    fs::write(
        dir_a.join("src/lib.rs"),
        src_a.replace("1 + 1, 2", "2 + 2, 4"),
    )
    .unwrap();
    let run_a_all = tmt(
        &dir_a,
        &[
            "--since",
            "HEAD",
            "--json",
            "--no-effects",
            "--weakened-tests=all",
        ],
    );
    let ja_all: Value = serde_json::from_str(&run_a_all.stdout).unwrap();
    assert!(
        ja_all["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["reason"] == "probe_compile_error"),
        "expected probe_compile_error diagnostic under --weakened-tests=all:\n{ja_all:#}"
    );
    assert!(
        ja_all["unviable_mutants"].as_u64().unwrap_or(0) >= 1,
        "expected unviable_mutants >= 1 under --weakened-tests=all:\n{ja_all:#}"
    );
    let run_a = tmt(
        &dir_a,
        &[
            "--since",
            "HEAD",
            "--json",
            "--no-effects",
            "--weakened-tests=changed-fns",
        ],
    );
    let ja: Value = serde_json::from_str(&run_a.stdout).unwrap();
    assert_eq!(run_a.code, 0, "{}\n{ja:#}", run_a.stderr);
    assert_eq!(ja["evaluation"], "partial", "{ja:#}");
    assert_eq!(ja["mutants_run"], 0, "{ja:#}");
    assert!(
        ja["skipped"].is_null() || ja["skipped"].as_array().is_some_and(Vec::is_empty),
        "{ja:#}"
    );
    assert_eq!(ja["skipped_sites"], 0, "{ja:#}");
    assert_eq!(ja["unviable_mutants"], 0, "{ja:#}");
    assert!(
        ja["weakened_checks"]["narrowed_out_sites"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "{ja:#}"
    );

    // Path B: edited test only reaches a `Planned::Nothing` site (`Duration + Duration` in `impl Into`).
    let src_b = r#"use std::time::Duration;
pub fn total(a: Duration, b: Duration) -> impl Into<Duration> { a + b }
pub fn gate(x: i32) -> bool { x >= 10 }
#[test]
fn untouched() {
    assert!(gate(10));
    assert!(!gate(9));
}
#[test]
fn edited() {
    let d: Duration = total(Duration::from_secs(1), Duration::from_secs(2)).into();
    assert_eq!(d.as_secs(), 3);
}
"#;
    let dir_b = temp_crate("weakened-path-b", src_b);
    fs::write(
        dir_b.join("src/lib.rs"),
        src_b
            .replace("from_secs(2)", "from_secs(3)")
            .replace("3);", "4);"),
    )
    .unwrap();
    let run_b = tmt(
        &dir_b,
        &[
            "--since",
            "HEAD",
            "--json",
            "--no-effects",
            "--weakened-tests=changed-fns",
        ],
    );
    let jb: Value = serde_json::from_str(&run_b.stdout).unwrap();
    assert_eq!(run_b.code, 0, "{}\n{jb:#}", run_b.stderr);
    assert_eq!(jb["evaluation"], "partial", "{jb:#}");
    assert_eq!(jb["mutants_run"], 0, "{jb:#}");
    assert!(
        jb["weakened_checks"]["sites"].as_u64().unwrap_or(0) >= 1,
        "expected matched Planned::Nothing site to remain in weakened_checks.sites:\n{jb:#}"
    );
}

#[test]
fn weakened_tests_capped_keeps_proven_weakened_input_gap_when_sibling_confirm_dropped() {
    let dir = temp_crate(
        "weakened-capped-sibling",
        r#"pub fn gate(x: i32) -> bool {
    x >= 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_gate() {
        assert!(gate(10));
        assert!(!gate(9));
    }
}
"#,
    );
    let base = git(&dir, &["rev-parse", "HEAD"]);
    // Weaken `gate(10)` -> `gate(20)` so `x >= 10` has multiple confirm survivors (`>`, `>= 11`, ...).
    fs::write(
        dir.join("src/lib.rs"),
        r#"pub fn gate(x: i32) -> bool {
    x >= 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_gate() {
        assert!(gate(20));
        assert!(!gate(9));
    }
}
"#,
    )
    .unwrap();

    let run = tmt(
        &dir,
        &[
            "--since",
            &base,
            "--max-weakened-mutants",
            "1",
            "--json",
            "--no-effects",
        ],
    );
    assert_eq!(
        run.code, 2,
        "proven weakened finding must still exit 2 even when sibling confirm mutants were capped:\nstderr={}\nstdout={}",
        run.stderr, run.stdout
    );
    let j: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(j["weakened_checks"]["skipped_reason"], "capped", "{j:#}");
    assert_eq!(j["weakened_checks"]["weakened"], 1, "{j:#}");
    assert_eq!(j["findings"].as_array().unwrap().len(), 1, "{j:#}");
}
