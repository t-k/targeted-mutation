//! What every output format says about one report must agree: a suppressed finding is in
//! none of them, the weakened list names only the weakened findings that are reported,
//! every SARIF result of a run has a fingerprint of its own within its rule, and text and
//! Markdown give the same counts and the same places.
//!
//! The report is made here the way the driver makes it: candidate findings, some of them
//! suppressed (by `// tmt:ignore` or the baseline; both take the finding out in the same
//! way), and the weakened list made from the weakened findings that are left. So these
//! properties check the renderers, given a report of that shape; that the driver builds
//! the weakened list that way is checked end to end in `tests/e2e.rs`, once for each kind
//! of suppression.

use std::collections::{BTreeSet, HashSet};

use proptest::prelude::*;
use serde_json::Value;
use targeted_mutation::report::{
    Audit, Evaluation, Finding, Location, Report, SourceDisagreement, SurvivorBreakdown,
    WeakenedChecks, finding_id, render_markdown, render_markdown_summary, render_sarif,
    render_text,
};

const FILE: &str = "src/lib.rs";

/// A finding the run found, before suppressions.
#[derive(Clone, Debug)]
struct Candidate {
    line: usize,
    column: usize,
    kind: u8,
    survivors: Vec<String>,
    has_id: bool,
    weakened: bool,
    suppressed: bool,
}

impl Candidate {
    fn code(&self) -> String {
        format!("code_{}_{}", self.line, self.column)
    }

    fn finding(&self) -> Finding {
        let mut at = Location {
            file: FILE.into(),
            line: self.line,
            column: self.column,
            code: self.code(),
            item: "f".into(),
            id: String::new(),
            ..Default::default()
        };
        let finding = |at: Location| match self.kind % 3 {
            0 => Finding::InputGap {
                at,
                survivors: self.survivors.clone(),
                survivor_count: self.survivors.len() as u128,
                add_tests: vec![],
                observed: None,
                tests: vec![],
                verified: false,
                likely_equivalent: None,
            },
            1 => Finding::AssertionGap {
                at,
                survivors: self.survivors.clone(),
                tests: vec!["tests::t".into()],
                effects: vec![],
                effects_of: None,
                effects_missing: None,
                witness: None,
                likely_equivalent: None,
            },
            _ => Finding::Survivor {
                at,
                survivors: self.survivors.clone(),
                witness: None,
                change_since: None,
                advice: None,
                likely_equivalent: None,
            },
        };
        if self.has_id {
            let kind = finding(at.clone()).kind();
            at.id = finding_id(kind, &at, 0);
        }
        finding(at)
    }
}

#[derive(Clone, Debug, Default)]
struct Extras {
    selective_disagreement: bool,
    source_disagreement: bool,
    unreported: bool,
}

/// The report the driver makes of `candidates` after suppressions, with each finding
/// one surviving mutant, one killed mutant, and what `extras` adds.
fn report_of(candidates: &[Candidate], extras: &Extras) -> Report {
    let kept: Vec<&Candidate> = candidates.iter().filter(|c| !c.suppressed).collect();
    let findings: Vec<Finding> = kept.iter().map(|c| c.finding()).collect();
    let weakened: Vec<Location> = kept
        .iter()
        .zip(&findings)
        .filter(|(c, _)| c.weakened)
        .map(|(_, f)| f.at().clone())
        .collect();
    let any_weakened = candidates.iter().any(|c| c.weakened);
    let weakened_total = candidates.iter().filter(|c| c.weakened).count();
    let suppressed = candidates.len() - kept.len();
    let suppressed_weakened = candidates
        .iter()
        .filter(|c| c.weakened && c.suppressed)
        .count();
    let (redundant_constant, unconfirmed_gap) = if extras.unreported { (2, 1) } else { (0, 0) };
    let survived = candidates.len() + redundant_constant + unconfirmed_gap;
    let at = |line: usize, code: &str| Location {
        file: FILE.into(),
        line,
        column: 1,
        code: code.into(),
        ..Location::default()
    };
    let audit = (extras.selective_disagreement || extras.source_disagreement).then(|| Audit {
        survivors: survived,
        sampled: 1,
        disagreements: if extras.selective_disagreement {
            vec![at(60, "y < 2")]
        } else {
            vec![]
        },
        rebuilt: usize::from(extras.source_disagreement),
        compared: usize::from(extras.source_disagreement),
        source_disagreements: if extras.source_disagreement {
            vec![SourceDisagreement {
                at: at(70, "a + b"),
                mutant: "`a - b`".into(),
                as_probe: "passes".into(),
                built: "fails".into(),
            }]
        } else {
            vec![]
        },
        ..Audit::default()
    });
    Report {
        package: "demo".into(),
        sites: candidates.len() + 1,
        mutants_run: survived + 1,
        mutants_killed: 1,
        mutants_survived: survived,
        survivor_breakdown: SurvivorBreakdown {
            reported: kept.len(),
            suppressed,
            redundant_constant,
            unconfirmed_gap,
            ..SurvivorBreakdown::default()
        },
        suppressed,
        findings,
        weakened,
        weakened_checks: any_weakened.then(|| WeakenedChecks {
            sites: weakened_total,
            evaluated: weakened_total,
            killed: 0,
            weakened: weakened_total - suppressed_weakened,
            suppressed: suppressed_weakened,
            ..WeakenedChecks::default()
        }),
        audit,
        ..Report::default()
    }
}

/// The `file:line` places a rendering names.
fn places(rendered: &str) -> BTreeSet<usize> {
    let needle = format!("{FILE}:");
    let mut found = BTreeSet::new();
    let mut rest = rendered;
    while let Some(start) = rest.find(&needle) {
        rest = &rest[start + needle.len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(line) = digits.parse() {
            found.insert(line);
        }
    }
    found
}

/// The places a report must name in text and Markdown.
fn expected_places(report: &Report) -> BTreeSet<usize> {
    let mut lines: BTreeSet<usize> = report.findings.iter().map(|f| f.at().line).collect();
    if let Some(audit) = &report.audit {
        lines.extend(audit.disagreements.iter().map(|at| at.line));
        lines.extend(audit.source_disagreements.iter().map(|d| d.at.line));
    }
    lines
}

/// What must hold in every format; `Err` says what does not.
fn check_outputs(candidates: &[Candidate], report: &Report) -> Result<(), String> {
    if !report.counts_reconcile() {
        return Err(format!("counts do not reconcile: {report:#?}"));
    }
    let kept_codes: HashSet<String> = candidates
        .iter()
        .filter(|c| !c.suppressed)
        .map(Candidate::code)
        .collect();
    // Code that only a suppressed finding has: it must be in no output.
    let gone: Vec<String> = candidates
        .iter()
        .filter(|c| c.suppressed && !kept_codes.contains(&c.code()))
        .map(Candidate::code)
        .collect();
    let text = render_text(report, false);
    let markdown = render_markdown(report, false);
    let summary = render_markdown_summary(report, false);
    let json = serde_json::to_string_pretty(report).unwrap();
    let sarif_text = render_sarif(report);
    for (format, rendered) in [
        ("text", &text),
        ("markdown", &markdown),
        ("markdown-summary", &summary),
        ("json", &json),
        ("sarif", &sarif_text),
    ] {
        if let Some(code) = gone.iter().find(|code| rendered.contains(code.as_str())) {
            return Err(format!("{format} names suppressed `{code}`:\n{rendered}"));
        }
    }

    // JSON: the weakened list is the unsuppressed weakened findings.
    let value: Value = serde_json::from_str(&json).unwrap();
    let listed = value["weakened"].as_array().map_or(0, Vec::len);
    let reported_weakened = candidates
        .iter()
        .filter(|c| c.weakened && !c.suppressed)
        .count();
    if listed != reported_weakened {
        return Err(format!(
            "json weakened has {listed}, expected {reported_weakened}"
        ));
    }
    if let Some(wc) = &report.weakened_checks
        && value["weakened_checks"]["weakened"] != listed
    {
        return Err(format!(
            "json weakened_checks.weakened {} != {listed}",
            wc.weakened
        ));
    }

    // SARIF: one weakened-test result per reported weakened finding, and fingerprints
    // that are unique in the run.
    let sarif: Value = serde_json::from_str(&sarif_text).unwrap();
    let results = sarif["runs"][0]["results"].as_array().unwrap();
    let weakened_results = results
        .iter()
        .filter(|r| r["ruleId"] == "weakened-test")
        .count();
    if weakened_results != reported_weakened {
        return Err(format!(
            "sarif has {weakened_results} weakened-test results, expected {reported_weakened}"
        ));
    }
    // A fingerprint names a result within its rule, so it is unique per rule.
    let mut fingerprints = HashSet::new();
    for result in results {
        let Some(prints) = result.get("partialFingerprints") else {
            continue;
        };
        let v3 = prints["tmtFindingId/v3"]
            .as_str()
            .ok_or_else(|| format!("no v3 fingerprint: {result:#}"))?;
        if prints["tmtFindingId/v2"].as_str().is_none_or(str::is_empty) {
            return Err(format!("no v2 fingerprint: {result:#}"));
        }
        let rule = result["ruleId"].as_str().unwrap_or_default().to_string();
        if !fingerprints.insert((rule, v3.to_string())) {
            return Err(format!("v3 fingerprint `{v3}` twice:\n{sarif_text}"));
        }
    }
    let with_id = report
        .findings
        .iter()
        .filter(|f| !f.at().id.is_empty())
        .count()
        + report
            .weakened
            .iter()
            .filter(|at| !at.id.is_empty())
            .count();
    if fingerprints.len() != with_id {
        return Err(format!(
            "{} fingerprints for {with_id} findings and weakened results with an id",
            fingerprints.len()
        ));
    }
    // A weakened-test result has the fingerprint of the finding it names.
    for result in results.iter().filter(|r| r["ruleId"] == "weakened-test") {
        let Some(v3) = result["partialFingerprints"]["tmtFindingId/v3"].as_str() else {
            continue;
        };
        let named = results.iter().any(|r| {
            r["ruleId"] != "weakened-test" && r["partialFingerprints"]["tmtFindingId/v3"] == v3
        });
        if !named {
            return Err(format!(
                "weakened-test fingerprint `{v3}` names no finding:\n{sarif_text}"
            ));
        }
    }

    // Text and Markdown: the same places and the same counts.
    let expected = expected_places(report);
    for (format, rendered) in [
        ("text", &text),
        ("markdown", &markdown),
        ("markdown-summary", &summary),
    ] {
        if places(rendered) != expected {
            return Err(format!(
                "{format} names {:?}, expected {expected:?}:\n{rendered}",
                places(rendered)
            ));
        }
    }
    let input = report
        .findings
        .iter()
        .filter(|f| matches!(f, Finding::InputGap { .. }))
        .count();
    let assertion = report
        .findings
        .iter()
        .filter(|f| matches!(f, Finding::AssertionGap { .. }))
        .count();
    let text_counts = format!("{input} input gaps, {assertion} assertion gaps");
    if !text.contains(&text_counts) {
        return Err(format!("text lacks `{text_counts}`:\n{text}"));
    }
    let md_counts = format!(
        "**Findings**: {} total ({input} input gaps, {assertion} assertion gaps, {} survivors",
        report.findings.len(),
        report.findings.len() - input - assertion
    );
    let unreported = report.survivor_breakdown.unreported();
    for (format, rendered) in [("markdown", &markdown), ("markdown-summary", &summary)] {
        if !rendered.contains(&md_counts) {
            return Err(format!("{format} lacks `{md_counts}`:\n{rendered}"));
        }
        let note = format!("{unreported} surviving mutants not reported as findings");
        if (unreported > 0) != rendered.contains(&note) || (unreported > 0) != text.contains(&note)
        {
            return Err(format!(
                "{format} and text disagree on `{note}`:\n{rendered}\n{text}"
            ));
        }
        if report.suppressed > 0
            && !rendered.contains(&format!("**Suppressed**: {}", report.suppressed))
        {
            return Err(format!("{format} lacks the suppressed count:\n{rendered}"));
        }
    }
    Ok(())
}

/// The candidates and extras of one row of `report_consistency.pict`.
fn row_case(cols: &[&str]) -> (Vec<Candidate>, Extras) {
    let (suppression, weakened, variants, audit, unreported) =
        (cols[0], cols[1], cols[2], cols[3], cols[4]);
    let candidate = |line: usize, survivors: &[&str]| Candidate {
        line,
        column: 5,
        kind: 0,
        survivors: survivors.iter().map(|s| s.to_string()).collect(),
        has_id: true,
        weakened: false,
        suppressed: false,
    };
    let mut all = match variants {
        "single" => vec![candidate(3, &["`x.max(lo)`"])],
        "distinct_survivors" => vec![
            candidate(3, &["`x.max(lo)`"]),
            candidate(3, &["`x.min(hi)`"]),
        ],
        "same_survivors" => vec![
            candidate(3, &["`x.min(hi)`"]),
            candidate(3, &["`x.min(hi)`"]),
        ],
        "no_id" => vec![
            Candidate {
                has_id: false,
                ..candidate(3, &["`x.max(lo)`"])
            },
            Candidate {
                has_id: false,
                ..candidate(3, &["`x.min(hi)`"])
            },
        ],
        other => panic!("unexpected variants: {other}"),
    };
    let weakened_candidate = |line: usize, suppressed: bool| Candidate {
        kind: 1,
        weakened: true,
        suppressed,
        ..candidate(line, &["delete `g();`"])
    };
    match weakened {
        "none" => {}
        "kept" => all.push(weakened_candidate(20, false)),
        "suppressed" => all.push(weakened_candidate(20, true)),
        "both" => {
            all.push(weakened_candidate(20, false));
            all.push(weakened_candidate(25, true));
        }
        other => panic!("unexpected weakened: {other}"),
    }
    let suppressed_candidate = |line: usize| Candidate {
        kind: 2,
        suppressed: true,
        ..candidate(line, &["`b`"])
    };
    match suppression {
        "none" => {}
        "inline" | "baseline" => all.push(suppressed_candidate(40)),
        "both" => {
            all.push(suppressed_candidate(40));
            all.push(suppressed_candidate(50));
        }
        other => panic!("unexpected suppression: {other}"),
    }
    let extras = Extras {
        selective_disagreement: matches!(audit, "selective" | "both"),
        source_disagreement: matches!(audit, "source" | "both"),
        unreported: match unreported {
            "none" => false,
            "some" => true,
            other => panic!("unexpected unreported: {other}"),
        },
    };
    (all, extras)
}

#[test]
fn zero_sites_after_narrowing_reconcile_across_formats() {
    let report = Report {
        evaluation: Some(Evaluation::Partial),
        weakened_checks: Some(WeakenedChecks {
            narrowed_to_changed_fns: true,
            narrowed_out_sites: 1,
            narrowed_out_mutants: 3,
            ..WeakenedChecks::default()
        }),
        ..Report::default()
    };
    check_outputs(&[], &report).unwrap();
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["evaluation"], "partial");
    assert_eq!(json["weakened_checks"]["narrowed_out_sites"], 1);
    assert_eq!(json["weakened_checks"]["narrowed_out_mutants"], 3);
}

#[test]
fn report_consistency_pict_table() {
    let table = include_str!("data/report_consistency.pict.tsv");
    let mut lines = table.lines().filter(|line| !line.trim().is_empty());
    let header: Vec<&str> = lines.next().unwrap().split('\t').collect();
    assert_eq!(
        header,
        [
            "suppression",
            "weakened",
            "variants",
            "audit",
            "unreported",
            "format"
        ]
    );
    let mut rows = 0;
    for line in lines {
        rows += 1;
        let cols: Vec<&str> = line.split('\t').collect();
        let (candidates, extras) = row_case(&cols);
        let report = report_of(&candidates, &extras);
        if let Err(why) = check_outputs(&candidates, &report) {
            panic!("row {line}: {why}");
        }
        // What the row's format itself must show.
        match cols[5] {
            "sarif" => {
                let sarif: Value = serde_json::from_str(&render_sarif(&report)).unwrap();
                let disagreements = sarif["runs"][0]["results"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|r| r["ruleId"] == "audit-disagreement")
                    .count();
                let expected = report
                    .audit
                    .as_ref()
                    .map_or(0, |a| a.disagreements.len() + a.source_disagreements.len());
                assert_eq!(disagreements, expected, "row {line}");
            }
            "markdown" | "markdown_summary" => {
                let md = if cols[5] == "markdown" {
                    render_markdown(&report, false)
                } else {
                    render_markdown_summary(&report, false)
                };
                if extras.source_disagreement {
                    assert!(
                        md.contains("`a - b`: passes as a probe, fails built"),
                        "row {line}:\n{md}"
                    );
                }
                if extras.selective_disagreement {
                    assert!(
                        md.contains("`src/lib.rs:60:1` — `y < 2`"),
                        "row {line}:\n{md}"
                    );
                }
            }
            "text" => {
                let text = render_text(&report, false);
                if extras.source_disagreement {
                    assert!(
                        text.contains("`a - b`: passes as a probe, fails built"),
                        "row {line}:\n{text}"
                    );
                }
            }
            "json" => {
                let json: Value = serde_json::to_value(&report).unwrap();
                assert_eq!(
                    json["findings"].as_array().unwrap().len(),
                    candidates.iter().filter(|c| !c.suppressed).count(),
                    "row {line}"
                );
            }
            other => panic!("unexpected format: {other}"),
        }
    }
    assert_eq!(rows, 29);
}

fn candidate() -> impl Strategy<Value = Candidate> {
    let survivor = prop::sample::select(vec!["`a`", "`b`", "`c`"]);
    (
        1usize..6,
        1usize..3,
        0u8..3,
        prop::collection::vec(survivor, 1..3),
        prop::bool::weighted(0.8),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(line, column, kind, survivors, has_id, weakened, suppressed)| Candidate {
                line,
                column,
                kind,
                survivors: survivors.into_iter().map(str::to_string).collect(),
                has_id,
                weakened,
                suppressed,
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn every_format_agrees_on_what_was_suppressed_and_reported(
        candidates in prop::collection::vec(candidate(), 0..10),
        selective_disagreement in any::<bool>(),
        source_disagreement in any::<bool>(),
        unreported in any::<bool>(),
    ) {
        let extras = Extras { selective_disagreement, source_disagreement, unreported };
        let report = report_of(&candidates, &extras);
        if let Err(why) = check_outputs(&candidates, &report) {
            prop_assert!(false, "{}", why);
        }
    }
}
