//! Integration, PICT-driven, and E2E tests for v0.22.0 cross-language dogfooding improvements
//! (ported from `targeted-mutation-ts` v0.11.1 audit):
//! - SARIF `untested-change` rule classification and safe relative URI validation/normalization
//! - Text report stable Finding ID display (`id: ...`) and `cargo tmt explain file:line` lookup
//! - `likely-equivalent` distinct summary tally and `--ignore-likely-equivalent` gate flag
//! - `--markdown-summary` / `--format markdown-summary` compact PR summary with `<details>` folding
//! - Checkpoint reuse reporting (`checkpoint_reused`) and cached-replay-safe progress ETA

mod common;

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;
use targeted_mutation::explain;
use targeted_mutation::report::{self, Analysis, Finding, LikelyEquivalent, Location, Report};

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
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("dogfood-v022-{name}"));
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

#[test]
fn pict_v022_matrix() {
    let tsv = include_str!("data/dogfooding_v022.pict.tsv");
    let mut rows = tsv.lines();
    let header = rows.next().expect("PICT header");
    assert_eq!(
        header,
        "SarifPath\tFindingCategory\tIgnoreLikelyEq\tOutputFormat\tExplainQuery"
    );

    let mut executed = 0usize;
    for (row_idx, line) in rows.enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 5, "row {row_idx}: {line}");
        let (sarif_path, category, ignore_le_str, format, explain_query) =
            (cols[0], cols[1], cols[2], cols[3], cols[4]);
        let ignore_le = ignore_le_str == "true";

        let (prefix, file, expected_uri): (&str, &str, Option<&str>) = match sarif_path {
            "relative_plain" => ("", "src/lib.rs", Some("src/lib.rs")),
            "relative_special_chars" => (
                "my crate/",
                "src/transfer #1?.rs",
                Some("my%20crate/src/transfer%20%231%3F.rs"),
            ),
            "relative_dot_norm" => (
                "crates/a",
                "src/./sub/../lib.rs",
                Some("crates/a/src/lib.rs"),
            ),
            "abs_posix" => ("", "/etc/passwd.rs", None),
            "win_drive" => ("", "C:/secret/lib.rs", None),
            "win_unc" => ("", r"\\server\share\lib.rs", None),
            "escaping_dotdot" => ("crates/a/", "../../../outside.rs", None),
            other => panic!("unexpected SarifPath: {other}"),
        };

        let at = Location {
            file: file.into(),
            line: 42,
            column: 10,
            code: "x.abs().floor()".into(),
            item: "compute".into(),
            id: format!("finding|{file}|compute|x.abs().floor()|0"),
            ..Default::default()
        };
        let likely = LikelyEquivalent {
            reason: "receiver is statically non-negative".into(),
            ignore_comment: "// tmt:ignore[input_gap@10:trunc] receiver is non-negative".into(),
        };

        let mut report = Report {
            package: "demo".into(),
            analysis: Analysis {
                package_path: prefix.into(),
                ..Analysis::default()
            },
            sites: 2,
            mutants_run: 2,
            mutants_killed: 1,
            mutants_survived: 1,
            checkpoint_reused: 1,
            ..Report::default()
        };

        let (finding, expected_sarif_rule, expected_has_gaps) = match category {
            "input_gap" => (
                Finding::InputGap {
                    at: at.clone(),
                    survivors: vec!["x > 0".into()],
                    survivor_count: 1,
                    add_tests: vec!["`x` = 0".into()],
                    observed: None,
                    tests: vec![],
                    verified: true,
                    likely_equivalent: None,
                },
                "input-gap",
                true,
            ),
            "assertion_gap" => (
                Finding::AssertionGap {
                    at: at.clone(),
                    survivors: vec!["x + 1".into()],
                    tests: vec!["t".into()],
                    effects: vec![],
                    effects_of: None,
                    effects_missing: None,
                    witness: None,
                    likely_equivalent: None,
                },
                "assertion-gap",
                true,
            ),
            "survivor" => (
                Finding::Survivor {
                    at: at.clone(),
                    survivors: vec!["x - 1".into()],
                    witness: None,
                    change_since: None,
                    advice: None,
                    likely_equivalent: None,
                },
                "survivor",
                true,
            ),
            "untested_change" => (
                Finding::Survivor {
                    at: at.clone(),
                    survivors: vec!["old_impl()".into()],
                    witness: None,
                    change_since: Some("HEAD~1".into()),
                    advice: None,
                    likely_equivalent: None,
                },
                "untested-change",
                true,
            ),
            "likely_eq_single" => (
                Finding::InputGap {
                    at: at.clone(),
                    survivors: vec!["x.abs().trunc()".into()],
                    survivor_count: 1,
                    add_tests: vec!["a negative non-integer".into()],
                    observed: None,
                    tests: vec![],
                    verified: true,
                    likely_equivalent: Some(likely.clone()),
                },
                "input-gap",
                !ignore_le,
            ),
            "likely_eq_weakened" => {
                report.weakened.push(at.clone());
                (
                    Finding::InputGap {
                        at: at.clone(),
                        survivors: vec!["x.abs().trunc()".into()],
                        survivor_count: 1,
                        add_tests: vec!["a negative non-integer".into()],
                        observed: None,
                        tests: vec![],
                        verified: true,
                        likely_equivalent: Some(likely.clone()),
                    },
                    "input-gap",
                    true, // weakened is NEVER ignored
                )
            }
            "likely_eq_bundled" => (
                Finding::InputGap {
                    at: at.clone(),
                    survivors: vec!["x.abs().trunc()".into(), "x.abs().ceil()".into()],
                    survivor_count: 2,
                    add_tests: vec!["a negative non-integer".into()],
                    observed: None,
                    tests: vec![],
                    verified: true,
                    likely_equivalent: Some(likely.clone()),
                },
                "input-gap",
                true, // bundled multi-edit is NEVER ignored
            ),
            other => panic!("unexpected FindingCategory: {other}"),
        };

        let is_likely_eq = finding.likely_equivalent().is_some();
        report.findings.push(finding);

        // Gate check
        assert_eq!(
            report.has_gaps_with_options(ignore_le),
            expected_has_gaps,
            "row {row_idx} ({category}, ignore_le={ignore_le})"
        );
        assert_eq!(
            report.likely_equivalent_count(),
            usize::from(is_likely_eq),
            "row {row_idx}"
        );

        // Format checks
        match format {
            "text" => {
                let text = report::render_text(&report, false);
                assert!(
                    text.contains(&format!("  id: {}", at.id)),
                    "row {row_idx}: {text}"
                );
                assert!(
                    text.contains("1 reused from checkpoint"),
                    "row {row_idx}: {text}"
                );
                if is_likely_eq {
                    assert!(
                        text.contains("(1 likely-equivalent)"),
                        "row {row_idx}: {text}"
                    );
                } else {
                    assert!(
                        !text.contains("likely-equivalent)"),
                        "row {row_idx}: {text}"
                    );
                }
            }
            "markdown" => {
                let md = report::render_markdown(&report, false);
                assert!(md.contains("## Findings (1)"), "row {row_idx}: {md}");
                assert!(!md.contains("<details>"), "row {row_idx}: {md}");
                assert!(
                    md.contains("- **Checkpoint reused**: 1"),
                    "row {row_idx}: {md}"
                );
                if is_likely_eq {
                    assert!(md.contains("1 likely-equivalent"), "row {row_idx}: {md}");
                }
            }
            "markdown_summary" => {
                let md = report::render_markdown_summary(&report, false);
                assert!(
                    md.contains("<details>\n<summary>Findings (1)</summary>"),
                    "row {row_idx}: {md}"
                );
                assert!(md.contains("</details>"), "row {row_idx}: {md}");
                assert!(
                    md.contains("- **Checkpoint reused**: 1"),
                    "row {row_idx}: {md}"
                );
                if is_likely_eq {
                    assert!(md.contains("1 likely-equivalent"), "row {row_idx}: {md}");
                }
            }
            "sarif" => {
                let sarif: Value = serde_json::from_str(&report::render_sarif(&report)).unwrap();
                let res = &sarif["runs"][0]["results"][0];
                assert_eq!(res["ruleId"], expected_sarif_rule, "row {row_idx}");
                match expected_uri {
                    Some(uri) => {
                        assert_eq!(
                            res["locations"][0]["physicalLocation"]["artifactLocation"]["uri"], uri,
                            "row {row_idx}"
                        );
                    }
                    None => {
                        assert!(
                            res.get("locations").is_none(),
                            "row {row_idx}: unsafe path {file} must not emit locations: {res}"
                        );
                    }
                }
            }
            other => panic!("unexpected OutputFormat: {other}"),
        }

        // Explain query checks
        let mut explain_report = report.clone();
        if explain_query == "file_line_ambiguous" {
            explain_report.findings.push(Finding::Survivor {
                at: Location {
                    file: file.into(),
                    line: 42,
                    column: 25,
                    code: "y + 1".into(),
                    item: "compute".into(),
                    id: format!("survivor|{file}|compute|y + 1|0"),
                    ..Default::default()
                },
                survivors: vec!["y - 1".into()],
                witness: None,
                change_since: None,
                advice: None,
                likely_equivalent: None,
            });
        }
        let json_str = serde_json::to_string(&explain_report).unwrap();
        let parsed = explain::parse_findings(&json_str).unwrap();
        match explain_query {
            "exact_id" => {
                let found = explain::resolve_findings(&parsed, &at.id).unwrap();
                assert_eq!(found.len(), 1);
                assert_eq!(found[0].id(), at.id);
            }
            "file_line_col" => {
                let q = format!("{}:42:10", file);
                let found = explain::resolve_findings(&parsed, &q).unwrap();
                assert_eq!(found.len(), 1);
                assert_eq!(found[0].id(), at.id);
            }
            "file_line_unique" => {
                let q = format!("{}:42", file);
                let found = explain::resolve_findings(&parsed, &q).unwrap();
                assert_eq!(found.len(), 1);
                assert_eq!(found[0].id(), at.id);
            }
            "file_line_ambiguous" => {
                let q = format!("{}:42", file);
                let err = explain::resolve_findings(&parsed, &q)
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("ambiguous"), "row {row_idx}: {err}");
                assert!(err.contains(":42:10"), "row {row_idx}: {err}");
                assert!(err.contains(":42:25"), "row {row_idx}: {err}");
            }
            "id_prefix" => {
                let prefix_q = &at.id[..12];
                let found = explain::resolve_findings(&parsed, prefix_q).unwrap();
                assert_eq!(found.len(), 1);
                assert_eq!(found[0].id(), at.id);
            }
            other => panic!("unexpected ExplainQuery: {other}"),
        }

        executed += 1;
    }
    assert!(executed >= 50, "expected >= 50 PICT rows, got {executed}");
}

#[test]
fn cli_ignore_likely_equivalent_markdown_summary_and_explain_file_line() {
    let dir = temp_dir("likely-eq-e2e");
    write_crate(
        &dir,
        "likely_eq_demo",
        &[(
            "src/lib.rs",
            r#"pub fn whole_magnitude(x: f64) -> f64 {
    x.abs().floor()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_negative_floor() {
        assert_eq!(whole_magnitude(2.7), 2.0);
        assert_eq!(whole_magnitude(-2.7), 2.0);
    }
}
"#,
        )],
    );

    // 1. Default strict run: exit 2, text output includes stable ID and likely-equivalent tally.
    let (code, stdout, stderr) = tmt(&dir, &[]);
    assert_eq!(code, 2, "stderr: {stderr}\nstdout: {stdout}");
    assert!(
        stdout.contains("  id: input_gap|src/lib.rs|whole_magnitude|"),
        "expected stable finding ID in text output:\n{stdout}"
    );
    assert!(
        stdout.contains("(1 likely-equivalent)"),
        "expected distinct likely-equivalent tally in text summary:\n{stdout}"
    );

    // 2. With --ignore-likely-equivalent: exit 0 while still reporting the finding and tally.
    let (code, stdout, stderr) = tmt(&dir, &["--ignore-likely-equivalent"]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(
        stdout.contains("(1 likely-equivalent)"),
        "stdout:\n{stdout}"
    );

    // 3. With --markdown-summary: compact <details> folding + tally.
    let (code, md, stderr) = tmt(&dir, &["--markdown-summary", "--ignore-likely-equivalent"]);
    assert_eq!(code, 0, "stderr: {stderr}\nmd:\n{md}");
    assert!(
        md.contains("<details>\n<summary>Findings (1)</summary>"),
        "expected folded findings:\n{md}"
    );
    assert!(md.contains("1 likely-equivalent"), "md:\n{md}");

    // 4. Pipe JSON into `cargo tmt explain src/lib.rs:2` (file:line without :col).
    let (code, json_out, stderr) = tmt(&dir, &["--json"]);
    assert_eq!(code, 2, "stderr: {stderr}");
    let mut child = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .args(["explain", "src/lib.rs:2"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(json_out.as_bytes())
        .unwrap();
    let explain_out = common::wait_within_limit(child).unwrap();
    assert_eq!(
        explain_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&explain_out.stderr)
    );
    let explain_stdout = String::from_utf8(explain_out.stdout).unwrap();
    assert!(
        explain_stdout.contains("src/lib.rs:2:"),
        "explain output:\n{explain_stdout}"
    );
}

#[test]
fn cli_checkpoint_resume_reports_reused_count() {
    let dir = temp_dir("checkpoint-reused");
    let work = temp_dir("checkpoint-reused-work");
    write_crate(
        &dir,
        "ckpt_demo",
        &[(
            "src/lib.rs",
            r#"pub fn add_one(x: i32) -> i32 {
    x + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn works() {
        assert_eq!(add_one(1), 2);
        assert_eq!(add_one(-1), 0);
    }
}
"#,
        )],
    );

    let work_str = work.to_str().unwrap();
    // Run 1: populate checkpoint (source-only so every mutant is recorded in source phase).
    let (code, _, stderr1) = tmt(
        &dir,
        &["--source-only", "--checkpoint", "--work-dir", work_str],
    );
    assert_eq!(code, 0, "run 1 stderr: {stderr1}");

    // Truncate the trailing `phase_completed` and `campaign_completed` JSONL events to
    // simulate an interrupted run resuming from checkpoint.
    let ckpt_path = work.join("checkpoint.jsonl");
    let raw = fs::read_to_string(&ckpt_path).unwrap();
    let mut lines: Vec<&str> = raw.lines().collect();
    let mut stripped = 0usize;
    while let Some(last) = lines.last() {
        let v: Value = serde_json::from_str(last).unwrap();
        let ev = v.get("event").and_then(Value::as_str).unwrap_or("");
        if ev == "campaign_completed" || ev == "phase_completed" {
            lines.pop();
            stripped += 1;
        } else {
            break;
        }
    }
    assert!(
        stripped >= 2,
        "expected trailing completion events to be stripped:\n{raw}"
    );
    fs::write(&ckpt_path, format!("{}\n", lines.join("\n"))).unwrap();

    let (code, stdout2, stderr2) = tmt(
        &dir,
        &["--source-only", "--checkpoint", "--work-dir", work_str],
    );
    assert_eq!(code, 0, "run 2 stderr: {stderr2}");
    assert!(
        stdout2.contains("reused from checkpoint"),
        "expected checkpoint reuse in text summary:\n{stdout2}"
    );
    assert!(
        stderr2.contains("tmt: checkpoint: reused"),
        "expected checkpoint reuse message on stderr:\n{stderr2}"
    );
    let resumed_log = fs::read_to_string(&ckpt_path).unwrap();
    assert!(
        resumed_log.lines().any(|line| {
            let v: Value = serde_json::from_str(line).unwrap();
            v.get("event").and_then(Value::as_str) == Some("phase_resumed")
                && v.get("reused").and_then(Value::as_u64).unwrap_or(0) > 0
                && v.get("pending").and_then(Value::as_u64) == Some(0)
        }),
        "expected phase_resumed with reused > 0 and pending == 0:\n{resumed_log}"
    );
}

#[test]
fn review_regressions_suppressed_weakened_idless_explain_and_details_escape() {
    // 1. Suppressed weakened finding (present in `weakened`, removed from `findings`) must NOT
    //    re-trigger exit 2 when `--ignore-likely-equivalent` is enabled.
    let suppressed_weakened = Report {
        package: "demo".into(),
        suppressed: 1,
        weakened: vec![Location {
            file: "src/lib.rs".into(),
            line: 10,
            column: 5,
            code: "x > 0".into(),
            ..Location::default()
        }],
        ..Report::default()
    };
    assert!(!suppressed_weakened.has_gaps_with_options(false));
    assert!(!suppressed_weakened.has_gaps_with_options(true));

    // 2. ID-less findings on the same line at different columns must be flagged as ambiguous.
    let idless_report = Report {
        package: "demo".into(),
        findings: vec![
            Finding::Survivor {
                at: Location {
                    file: "src/lib.rs".into(),
                    line: 10,
                    column: 5,
                    code: "a + b".into(),
                    ..Location::default()
                },
                survivors: vec!["a - b".into()],
                witness: None,
                change_since: None,
                advice: None,
                likely_equivalent: None,
            },
            Finding::Survivor {
                at: Location {
                    file: "src/lib.rs".into(),
                    line: 10,
                    column: 18,
                    code: "c + d".into(),
                    ..Location::default()
                },
                survivors: vec!["c - d".into()],
                witness: None,
                change_since: None,
                advice: None,
                likely_equivalent: None,
            },
        ],
        ..Report::default()
    };
    let parsed = explain::parse_findings(&serde_json::to_string(&idless_report).unwrap()).unwrap();
    let err = explain::resolve_findings(&parsed, "src/lib.rs:10")
        .unwrap_err()
        .to_string();
    assert!(err.contains("ambiguous"), "expected ambiguous error: {err}");

    // 3. Raw `</details>` in finding body text must not break out of `<details>` folding.
    let details_report = Report {
        package: "demo".into(),
        findings: vec![Finding::Survivor {
            at: Location {
                file: "src/lib.rs".into(),
                line: 5,
                column: 1,
                code: "render()".into(),
                id: "survivor|src/lib.rs|render|render()|0".into(),
                ..Location::default()
            },
            survivors: vec!["ok".into()],
            witness: None,
            change_since: None,
            advice: Some("avoid ``unbalanced </details><script>alert(1)</script> and `ok`".into()),
            likely_equivalent: None,
        }],
        ..Report::default()
    };
    let summary = report::render_markdown_summary(&details_report, false);
    assert_eq!(
        summary.matches("</details>").count(),
        1,
        "only the real closing tag should exist:\n{summary}"
    );
    assert!(
        summary.contains("&lt;/details&gt;&lt;script&gt;"),
        "expected escaped HTML tags even after unbalanced backtick:\n{summary}"
    );
    assert!(
        summary.contains("and `ok`"),
        "expected valid inline code span to remain intact:\n{summary}"
    );
}
