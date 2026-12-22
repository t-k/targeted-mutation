//! Integration, PICT-driven, and E2E tests for cross-TMT v0.11.3 dogfooding fixes:
//! - Literal-preserving whitespace normalization in `finding_id` / `report::location`
//! - Baseline v3 metadata guard validation, mismatch warning, and unscoped partial migration dedup
//! - `--audit` bypassing `--checkpoint` cache reuse and public `checkpoint_reused <= mutants_run`
//! - SARIF 2.1.0 `result.properties`, omitted `startColumn` when `0`, omitted empty `partialFingerprints`
//! - Standalone witness `evaluated_lines` / `killed_by_loc` integration for unused `// tmt:ignore` warnings
//! - Machine-readable `capabilities`, `--emit-todos` traceability (`[findingId]` and `Source test`),
//!   and `INPUT GAP` reached tests (`reached by:`).

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{OutputWithinLimit, fixture_command};
use targeted_mutation::baseline::{self, BaselineMatch, PartialScope};
use targeted_mutation::explain;
use targeted_mutation::instrument::{LiteralSide, Site, SiteKind};
use targeted_mutation::plan::CmpOp;
use targeted_mutation::report::{self, Capabilities, Finding, Report, VerifiedWitness};
use targeted_mutation::scope::Scope;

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
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cross-tmt-v0113-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_crate(dir: &Path, name: &str, files: &[(&str, &str)]) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n"
        ),
    )
    .unwrap();
    for (rel, content) in files {
        let full = dir.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, content).unwrap();
    }
}

fn make_cmp_site(text: &str, line: usize, column: usize) -> Site {
    Site {
        id: 1,
        start: 0,
        end: text.len(),
        line,
        column,
        text: text.to_string(),
        kind: SiteKind::Cmp {
            op: CmpOp::Eq,
            lhs: "s".to_string(),
            rhs: text.to_string(),
            literal: LiteralSide::None,
            gap: (0, 0),
            guarded_ne: false,
            guarded_ne_if_primitive: false,
        },
    }
}

#[test]
fn pict_cross_tmt_v0113_matrix() {
    let table = include_str!("data/cross_tmt_v0113.pict.tsv");
    let mut rows = 0usize;
    let dir = temp_dir("pict-matrix");

    for line in table.lines().skip(1) {
        if line.trim().is_empty() {
            continue;
        }
        rows += 1;
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 4, "unexpected PICT row: {line}");
        let (lit_kind, baseline_case, sarif_loc, finding_shape) =
            (cols[0], cols[1], cols[2], cols[3]);

        // 1. Literal-preserving normalization via report::location.
        let (raw_code, expected_code, distinct_code) = match lit_kind {
            "none" => ("x   >=   10", "x >= 10", None),
            "regular_str" => ("s  ==  \"a  b\"", "s == \"a  b\"", Some("s == \"a b\"")),
            "raw_str" => (
                "s  ==  r#\"a  b\"#",
                "s == r#\"a  b\"#",
                Some("s == r#\"a b\"#"),
            ),
            "byte_str" => ("b  ==  b\"a  b\"", "b == b\"a  b\"", Some("b == b\"a b\"")),
            "char_lit" => ("c  ==  ' '", "c == ' '", Some("c == 'x'")),
            "lifetime" => ("fn  f<'a>(s:  &'a  str)", "fn f<'a>(s: &'a str)", None),
            other => panic!("unexpected LiteralKind: {other}"),
        };
        let col_num = match sarif_loc {
            "col_positive_with_id" => 12,
            "col_zero_no_id" => 0,
            other => panic!("unexpected SarifLoc: {other}"),
        };
        let site = make_cmp_site(raw_code, 7, col_num);
        let mut at = report::location("src/lib.rs", &site);
        at.item = "check".to_string();
        assert_eq!(at.code, expected_code, "row {rows} ({lit_kind})");
        if let Some(other_raw) = distinct_code {
            let other_site = make_cmp_site(other_raw, 7, col_num);
            let mut other_at = report::location("src/lib.rs", &other_site);
            other_at.item = "check".to_string();
            assert_ne!(
                report::finding_id("input_gap", &at, 0),
                report::finding_id("input_gap", &other_at, 0),
                "distinct literals must not collide in finding_id (row {rows})"
            );
        }

        let id_str = match sarif_loc {
            "col_positive_with_id" => report::finding_id(
                match finding_shape {
                    "input_gap_reached" => "input_gap",
                    "assertion_gap_witness" => "assertion_gap",
                    "survivor_change" => "survivor",
                    other => panic!("unexpected FindingShape: {other}"),
                },
                &at,
                0,
            ),
            "col_zero_no_id" => String::new(),
            _ => unreachable!(),
        };
        at.id = id_str.clone();

        // 2. Construct finding shape.
        let finding = match finding_shape {
            "input_gap_reached" => Finding::InputGap {
                at: at.clone(),
                survivors: vec!["`s != ...`".into()],
                survivor_count: 1,
                add_tests: vec!["a case where the comparison differs".into()],
                observed: Some("observed: only true".into()),
                tests: vec!["tests::handles_basic".into()],
                verified: true,
                likely_equivalent: None,
            },
            "assertion_gap_witness" => Finding::AssertionGap {
                at: at.clone(),
                survivors: vec!["`x > 10`".into()],
                tests: vec!["tests::runs_check".into()],
                effects: vec!["return value".into()],
                effects_of: Some("`x > 10`".into()),
                effects_missing: None,
                witness: Some(VerifiedWitness {
                    call: "check(10)".into(),
                    original: "true".into(),
                    mutant: "false".into(),
                    assertion: "assert_eq!(check(10), true);".into(),
                    field: None,
                    guidance: None,
                    individually_killed: None,
                    in_test: Some("tests::runs_check".into()),
                    in_test_line: Some(42),
                    in_test_column: Some(9),
                }),
                likely_equivalent: None,
            },
            "survivor_change" => Finding::Survivor {
                at: at.clone(),
                survivors: vec!["reverted change".into()],
                witness: None,
                change_since: Some("origin/main".into()),
                advice: Some("add a test for the changed branch".into()),
                likely_equivalent: None,
            },
            other => panic!("unexpected FindingShape: {other}"),
        };

        // 3. Baseline behavior (always use a non-empty ID for baseline matching).
        let mut bl_finding = finding.clone();
        if bl_finding.at().id.is_empty() {
            bl_finding.at_mut().id = report::finding_id(bl_finding.kind(), bl_finding.at(), 0);
        }
        let bl_id = bl_finding.at().id.clone();
        let bl_path = dir.join(format!("baseline-row-{rows}.json"));
        match baseline_case {
            "v3_match" => {
                baseline::write_scoped(
                    &bl_path,
                    "demo",
                    "",
                    &[bl_finding.clone()],
                    None,
                    Some("demo"),
                )
                .unwrap();
                let loaded = baseline::load(&bl_path).unwrap();
                assert_eq!(
                    loaded.check_in_package("demo", &bl_finding),
                    BaselineMatch::Suppressed,
                    "row {rows}: v3_match"
                );
            }
            "v3_mismatch_code" => {
                let json = serde_json::json!({
                    "version": 3,
                    "package": "demo",
                    "findings": [{
                        "id": bl_id,
                        "package": "demo",
                        "kind": bl_finding.kind(),
                        "file": bl_finding.at().file,
                        "item": bl_finding.at().item,
                        "code": "completely_different_expr >= 999",
                        "reason": "old entry"
                    }]
                });
                fs::write(&bl_path, serde_json::to_string_pretty(&json).unwrap()).unwrap();
                let loaded = baseline::load(&bl_path).unwrap();
                assert!(
                    matches!(
                        loaded.check_in_package("demo", &bl_finding),
                        BaselineMatch::Mismatched { ref reason } if reason.contains("code:")
                    ),
                    "row {rows}: v3_mismatch_code must not suppress"
                );
                assert!(!loaded.knows_in_package("demo", &bl_finding));
            }
            "v3_mismatch_kind" => {
                let wrong_kind = if bl_finding.kind() == "input_gap" {
                    "assertion_gap"
                } else {
                    "input_gap"
                };
                let json = serde_json::json!({
                    "version": 3,
                    "package": "demo",
                    "findings": [{
                        "id": bl_id,
                        "package": "demo",
                        "kind": wrong_kind,
                        "file": bl_finding.at().file,
                        "item": bl_finding.at().item,
                        "code": bl_finding.at().code,
                        "reason": "old kind"
                    }]
                });
                fs::write(&bl_path, serde_json::to_string_pretty(&json).unwrap()).unwrap();
                let loaded = baseline::load(&bl_path).unwrap();
                assert!(
                    matches!(
                        loaded.check_in_package("demo", &bl_finding),
                        BaselineMatch::Mismatched { ref reason } if reason.contains("kind:")
                    ),
                    "row {rows}: v3_mismatch_kind must not suppress"
                );
            }
            "v2_legacy" => {
                let json = serde_json::json!({
                    "version": 2,
                    "findings": [bl_id]
                });
                fs::write(&bl_path, serde_json::to_string_pretty(&json).unwrap()).unwrap();
                let loaded = baseline::load(&bl_path).unwrap();
                assert_eq!(
                    loaded.check_in_package("demo", &bl_finding),
                    BaselineMatch::Suppressed,
                    "row {rows}: v2_legacy must remain backwards-compatible"
                );
            }
            "unscoped_partial_migrate" => {
                // Existing baseline without top-level `package` may be shared across packages:
                // partial update for `demo` preserves the unscoped entry and inherits its reason.
                let json = serde_json::json!({
                    "version": 3,
                    "findings": [{
                        "id": bl_id,
                        "kind": bl_finding.kind(),
                        "file": bl_finding.at().file,
                        "item": bl_finding.at().item,
                        "code": bl_finding.at().code,
                        "reason": "keep this reason"
                    }]
                });
                fs::write(&bl_path, serde_json::to_string_pretty(&json).unwrap()).unwrap();
                let scope = Scope::parse_lines(&["src/lib.rs:7".to_string()]).unwrap();
                let partial = PartialScope {
                    scope: Some(&scope),
                    exclude_files: &[],
                    exclude_base_dir: None,
                    exclude_allowed_root: None,
                    preserve_all_existing: false,
                };
                let summary = baseline::write_scoped(
                    &bl_path,
                    "demo",
                    "",
                    &[bl_finding.clone()],
                    Some(&partial),
                    Some("demo"),
                )
                .unwrap();
                assert_eq!(
                    summary.written, 2,
                    "row {rows}: shared unscoped entry must remain for other packages on partial update"
                );
                let raw: serde_json::Value =
                    serde_json::from_str(&fs::read_to_string(&bl_path).unwrap()).unwrap();
                assert!(raw.get("package").is_none());
                let arr = raw["findings"].as_array().unwrap();
                let demo_entry = arr.iter().find(|e| e["package"] == "demo").unwrap();
                assert_eq!(demo_entry["reason"], "keep this reason");
                // Another package can still load and suppress via the preserved unscoped entry.
                let loaded = baseline::load(&bl_path).unwrap();
                assert_eq!(
                    loaded.check_in_package("other_pkg", &bl_finding),
                    BaselineMatch::Suppressed
                );
            }
            other => panic!("unexpected BaselineCase: {other}"),
        }

        // 4. SARIF 2.1.0 properties, startColumn omission, partialFingerprints omission.
        let rep = Report {
            package: "demo".into(),
            capabilities: Capabilities::default(),
            findings: vec![finding.clone()],
            ..Report::default()
        };

        let sarif: serde_json::Value = serde_json::from_str(&report::render_sarif(&rep)).unwrap();
        assert_eq!(sarif["runs"][0]["columnKind"], "unicodeCodePoints");
        let res = &sarif["runs"][0]["results"][0];
        let region = &res["locations"][0]["physicalLocation"]["region"];
        assert_eq!(region["startLine"], 7);
        match sarif_loc {
            "col_positive_with_id" => {
                assert_eq!(region["startColumn"], 12);
                assert_eq!(res["partialFingerprints"]["tmtFindingId/v2"], id_str);
                assert_eq!(res["properties"]["findingId"], id_str);
            }
            "col_zero_no_id" => {
                assert!(
                    region.get("startColumn").is_none(),
                    "row {rows}: startColumn must be omitted when column == 0"
                );
                assert!(
                    res.get("partialFingerprints").is_none(),
                    "row {rows}: partialFingerprints must be omitted when id is empty"
                );
                assert!(res["properties"].get("findingId").is_none());
            }
            _ => unreachable!(),
        }
        assert_eq!(res["properties"]["kind"], finding.kind());
        assert_eq!(res["properties"]["code"], expected_code);
        match finding_shape {
            "input_gap_reached" => {
                assert_eq!(res["properties"]["tests"][0], "tests::handles_basic");
                assert!(
                    res["message"]["text"]
                        .as_str()
                        .unwrap()
                        .contains("reached by: tests::handles_basic")
                );
            }
            "assertion_gap_witness" => {
                assert_eq!(res["properties"]["witness"]["in_test"], "tests::runs_check");
                assert_eq!(res["properties"]["tests"][0], "tests::runs_check");
            }
            "survivor_change" => {
                assert_eq!(res["properties"]["changeSince"], "origin/main");
                assert_eq!(
                    res["properties"]["advice"],
                    "add a test for the changed branch"
                );
            }
            _ => unreachable!(),
        }

        // 5. `--emit-todos` traceability (`[findingId]`, `Reaching tests`, `Source test`).
        let todos = explain::render_todo_stubs(&[rep]).unwrap();
        match sarif_loc {
            "col_positive_with_id" => {
                let escaped_id = format!("{id_str:?}");
                let inner_escaped = &escaped_id[1..escaped_id.len() - 1];
                assert!(
                    todos.contains(&format!("// ID: {id_str}"))
                        && todos.contains(&format!("[{inner_escaped}]")),
                    "row {rows}: todo stub should embed [findingId]"
                );
            }
            "col_zero_no_id" => {
                assert!(
                    !todos.contains("[]"),
                    "row {rows}: empty id should not emit []"
                );
            }
            _ => unreachable!(),
        }
        match finding_shape {
            "input_gap_reached" => {
                assert!(todos.contains("// Reaching tests: tests::handles_basic"));
            }
            "assertion_gap_witness" => {
                assert!(todos.contains("// Source test: tests::runs_check (src/lib.rs:42:9)"));
            }
            "survivor_change" => {
                assert!(todos.contains("// Advice: add a test for the changed branch"));
            }
            _ => unreachable!(),
        }
    }

    assert!(rows >= 30, "expected at least 30 PICT rows, got {rows}");
}

#[test]
fn cli_json_capabilities_and_input_gap_reached_tests() {
    let dir = temp_dir("capabilities-reached");
    write_crate(
        &dir,
        "cap_demo",
        &[(
            "src/lib.rs",
            r#"
pub fn is_adult(age: i32) -> bool {
    age >= 18
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_above_threshold() {
        assert!(is_adult(25));
        assert!(!is_adult(10));
    }
}
"#,
        )],
    );

    let (code, stdout, stderr) = tmt(&dir, &["--format", "json"]);
    assert_eq!(code, 2, "expected input gap (exit 2), stderr: {stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();

    // Capabilities section is present and accurate for probe + cargo mode.
    let caps = &json["capabilities"];
    assert_eq!(caps["tool_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(caps["test_tool"], "cargo");
    assert_eq!(caps["operand_recording"], true);
    assert_eq!(caps["threshold_synthesis"], true);
    assert_eq!(caps["reachability"], true);

    // InputGap records reaching tests.
    let finding = &json["findings"][0];
    assert_eq!(finding["kind"], "input_gap");
    let tests = finding["tests"].as_array().unwrap();
    assert!(
        tests
            .iter()
            .any(|t| t.as_str().unwrap().contains("checks_above_threshold")),
        "expected reaching test on InputGap, got {tests:?}"
    );

    // Text output includes `reached by:`.
    let (code_txt, stdout_txt, _) = tmt(&dir, &[]);
    assert_eq!(code_txt, 2);
    assert!(
        stdout_txt.contains("reached by:") && stdout_txt.contains("checks_above_threshold"),
        "expected `reached by:` in text output:\n{stdout_txt}"
    );
}

#[test]
fn cli_baseline_metadata_mismatch_warns_and_does_not_suppress() {
    let dir = temp_dir("baseline-mismatch");
    write_crate(
        &dir,
        "bl_mismatch",
        &[(
            "src/lib.rs",
            r#"
pub fn is_adult(age: i32) -> bool {
    age >= 18
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_above_threshold() {
        assert!(is_adult(25));
        assert!(!is_adult(10));
    }
}
"#,
        )],
    );

    let bl_path = dir.join("baseline.json");
    let (code, _, stderr) = tmt(&dir, &["--write-baseline", bl_path.to_str().unwrap()]);
    assert_eq!(
        code, 2,
        "write-baseline should still exit 2 on gaps: {stderr}"
    );
    assert!(bl_path.exists(), "baseline.json should be written");

    // Tamper with the stored `code` metadata while keeping the same `id`.
    let mut bl: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&bl_path).unwrap()).unwrap();
    bl["findings"][0]["code"] = serde_json::json!("other_var >= 999");
    fs::write(&bl_path, serde_json::to_string_pretty(&bl).unwrap()).unwrap();

    // Applying the mismatched baseline must NOT suppress the finding and must warn on stderr.
    let (code2, stdout2, stderr2) = tmt(
        &dir,
        &["--baseline", bl_path.to_str().unwrap(), "--format", "json"],
    );
    assert_eq!(
        code2, 2,
        "mismatched baseline must not suppress finding (stderr: {stderr2})"
    );
    assert!(
        stderr2.contains("did not match finding metadata") && stderr2.contains("not suppressing"),
        "expected metadata mismatch warning on stderr, got:\n{stderr2}"
    );
    let json2: serde_json::Value = serde_json::from_str(&stdout2).unwrap();
    assert_eq!(json2["suppressed"], 0);
    assert_eq!(json2["findings"].as_array().unwrap().len(), 1);
}

#[test]
fn cli_checkpoint_with_audit_bypasses_audit_cache_and_bounds_reused() {
    let dir = temp_dir("checkpoint-audit");
    write_crate(
        &dir,
        "cp_audit",
        &[(
            "src/lib.rs",
            r#"
pub fn classify(x: i32) -> &'static str {
    if x >= 10 {
        "high"
    } else {
        "low"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic() {
        assert_eq!(classify(20), "high");
        assert_eq!(classify(1), "low");
    }
}
"#,
        )],
    );

    let work_dir = dir.join("tmt-work");
    let work_arg = work_dir.to_str().unwrap();

    // First run populates the checkpoint and runs audit live.
    let (code1, stdout1, stderr1) = tmt(
        &dir,
        &[
            "--work-dir",
            work_arg,
            "--checkpoint",
            "--audit",
            "1",
            "--format",
            "json",
        ],
    );
    assert_eq!(code1, 2, "first run failed: {stderr1}");
    let json1: serde_json::Value = serde_json::from_str(&stdout1).unwrap();
    assert!(json1["audit"].is_object());

    // Checkpoint file must not contain an "audit" phase.
    let cp_path = work_dir.join("checkpoint.jsonl");
    let cp_text = fs::read_to_string(&cp_path).unwrap();
    assert!(
        !cp_text.contains("\"phase\":\"audit\""),
        "audit phase must not be cached in checkpoint.jsonl:\n{cp_text}"
    );

    // Second run resumes from checkpoint; audit runs live and checkpoint_reused <= mutants_run.
    let (code2, stdout2, stderr2) = tmt(
        &dir,
        &[
            "--work-dir",
            work_arg,
            "--checkpoint",
            "--audit",
            "1",
            "--format",
            "json",
        ],
    );
    assert_eq!(code2, 2, "second run failed: {stderr2}");
    let json2: serde_json::Value = serde_json::from_str(&stdout2).unwrap();
    let mutants_run = json2["mutants_run"].as_u64().unwrap();
    let reused = json2["checkpoint_reused"].as_u64().unwrap_or(0);
    assert!(
        reused <= mutants_run,
        "checkpoint_reused ({reused}) must never exceed mutants_run ({mutants_run})"
    );
    assert!(
        !stderr2.contains("cached results for audit"),
        "audit phase must bypass checkpoint cache on resume:\n{stderr2}"
    );
}

#[test]
fn review_regressions_baseline_unscoped_guards_and_list_capabilities() {
    let dir = temp_dir("review-regressions");
    let site = make_cmp_site("x >= 10", 5, 4);
    let mut at = report::location("src/lib.rs", &site);
    at.item = "check".to_string();
    at.id = report::finding_id("input_gap", &at, 0);
    let finding = Finding::InputGap {
        at: at.clone(),
        survivors: vec!["`x > 10`".into()],
        survivor_count: 1,
        add_tests: vec!["`x` = 10".into()],
        observed: None,
        tests: vec![],
        verified: true,
        likely_equivalent: None,
    };

    // 1. Shared multi-package baseline with an unscoped entry: partial update for pkg_a
    // must keep the unscoped entry so pkg_b remains suppressed.
    let shared_bl = dir.join("shared-baseline.json");
    let shared_json = serde_json::json!({
        "version": 3,
        "findings": [
            {
                "id": at.id,
                "kind": "input_gap",
                "file": "src/lib.rs",
                "item": "check",
                "code": "x >= 10",
                "reason": "shared legacy reason"
            },
            {
                "id": "input_gap|src/other.rs|f|y > 0|0",
                "package": "pkg_b",
                "kind": "input_gap",
                "file": "src/other.rs",
                "item": "f",
                "code": "y > 0",
                "reason": "pkg_b entry"
            }
        ]
    });
    fs::write(
        &shared_bl,
        serde_json::to_string_pretty(&shared_json).unwrap(),
    )
    .unwrap();
    let scope = Scope::parse_lines(&["src/lib.rs:5".to_string()]).unwrap();
    let partial = PartialScope {
        scope: Some(&scope),
        exclude_files: &[],
        exclude_base_dir: None,
        exclude_allowed_root: None,
        preserve_all_existing: false,
    };
    baseline::write_scoped(
        &shared_bl,
        "pkg_a",
        "",
        std::slice::from_ref(&finding),
        Some(&partial),
        None,
    )
    .unwrap();
    let loaded_shared = baseline::load(&shared_bl).unwrap();
    assert_eq!(
        loaded_shared.check_in_package("pkg_a", &finding),
        BaselineMatch::Suppressed
    );
    assert_eq!(
        loaded_shared.check_in_package("pkg_b", &finding),
        BaselineMatch::Suppressed,
        "pkg_b must remain suppressed by the preserved unscoped entry"
    );

    // 2. Single-package partial update with a metadata-mismatched unscoped entry:
    // must neither delete the mismatched entry nor steal its reason.
    let mismatch_bl = dir.join("mismatch-baseline.json");
    let mismatch_json = serde_json::json!({
        "version": 3,
        "findings": [{
            "id": at.id,
            "kind": "input_gap",
            "file": "src/lib.rs",
            "item": "check",
            "code": "other_expr >= 99",
            "reason": "do not transfer this reason"
        }]
    });
    fs::write(
        &mismatch_bl,
        serde_json::to_string_pretty(&mismatch_json).unwrap(),
    )
    .unwrap();
    baseline::write_scoped(
        &mismatch_bl,
        "demo",
        "",
        std::slice::from_ref(&finding),
        Some(&partial),
        Some("demo"),
    )
    .unwrap();
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&mismatch_bl).unwrap()).unwrap();
    let entries = raw["findings"].as_array().unwrap();
    assert_eq!(
        entries.len(),
        2,
        "mismatched unscoped entry must be preserved alongside new entry"
    );
    let demo_entry = entries.iter().find(|e| e["package"] == "demo").unwrap();
    assert_eq!(
        demo_entry["reason"], "",
        "mismatched unscoped reason must not transfer to new finding"
    );

    // 3. `--list --format json` reports probe capabilities as inactive.
    let list_dir = temp_dir("list-capabilities");
    write_crate(
        &list_dir,
        "list_caps",
        &[("src/lib.rs", "pub fn f(x: i32) -> bool { x >= 10 }\n")],
    );
    let (code, stdout, stderr) = tmt(&list_dir, &["--list", "--format", "json"]);
    assert_eq!(code, 0, "--list failed: {stderr}");
    let list_json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(list_json["capabilities"]["operand_recording"], false);
    assert_eq!(list_json["capabilities"]["threshold_synthesis"], false);
    assert_eq!(list_json["capabilities"]["reachability"], false);
}
