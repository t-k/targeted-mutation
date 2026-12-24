//! Integration, PICT-driven, and E2E tests for v0.21.0 cross-language dogfooding improvements:
//! - `// tmt:ignore[...]` typo suggestions (`did you mean`) and unused-directive available selectors
//! - Static non-negative rounding hints and `likely_equivalent` annotations with copy-pasteable ignore
//! - `--format markdown` (single, workspace, `--list`, partial, interrupted) and unreached-file summary
//! - `cargo tmt explain <ID> [--from FILE]` (JSON, workspace JSON, JSONL, piped stdin)
//! - `--emit-todos <FILE>` safe exclusive Rust test stub generation

mod common;

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;
use targeted_mutation::baseline::suggest_ignore_scope;
use targeted_mutation::explain;
use targeted_mutation::instrument::{self, RoundingOp, Site, SiteKind};
use targeted_mutation::plan::Mutation;
use targeted_mutation::report::{
    self, Candidate, CandidateEdit, Evaluation, Finding, LikelyEquivalent, Location, Report,
};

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
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("dogfood-v021-{name}"));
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

fn sample_report(state: &str, with_unreached_file: bool) -> Report {
    let mut rep = Report {
        package: "demo".into(),
        sites: 3,
        mutants_run: 2,
        mutants_killed: 1,
        mutants_survived: 1,
        ..Report::default()
    };
    match state {
        "normal_gaps" | "partial" | "interrupted" => {
            let at = Location {
                file: "src/lib.rs".into(),
                line: 10,
                column: 12,
                code: "x >= 0".into(),
                item: "check".into(),
                id: "input_gap|src/lib.rs|check|x >= 0|0".into(),
                ..Default::default()
            };
            rep.findings.push(Finding::InputGap {
                at,
                survivors: vec!["x > 0".into()],
                survivor_count: 1,
                add_tests: vec!["`x` = 0".into()],
                observed: Some("nearest values the tests passed: `x` = 5".into()),
                tests: vec![],
                verified: true,
                likely_equivalent: None,
            });
            if state == "partial" {
                rep.mutants_not_built = 2;
                rep.evaluation = Some(Evaluation::Partial);
            } else if state == "interrupted" {
                rep.interrupted = true;
                rep.mutants_not_evaluated = 1;
                rep.evaluation = Some(Evaluation::Partial);
            }
        }
        "no_gaps" => {
            rep.mutants_killed = 2;
            rep.mutants_survived = 0;
        }
        "list_mode" => {
            rep.mutants = Some(vec![Candidate {
                rule: "comparison-boundary",
                what: ">=".into(),
                into: ">".into(),
                requires_rebuild: false,
                edits: vec![CandidateEdit {
                    file: "src/lib.rs".into(),
                    line: 10,
                    column: 12,
                    start: 0,
                    end: 2,
                    before: ">=".into(),
                    replacement: ">".into(),
                }],
            }]);
        }
        other => panic!("unexpected state: {other}"),
    }
    if with_unreached_file {
        rep.unreached.push(Location {
            file: "src/dead.rs".into(),
            line: 4,
            column: 5,
            code: "a > b".into(),
            item: "unused".into(),
            id: String::new(),
            ..Default::default()
        });
        rep.unreached_files.push("src/dead.rs".into());
    }
    rep
}

#[test]
fn pict_dogfooding_v021_matrix() {
    let table = include_str!("data/dogfooding_v021.pict.tsv");
    let mut lines = table.lines();
    let header = lines.next().expect("header");
    assert_eq!(header, "Feature\tReportState\tInputSource\tEdgeCase");

    let dir = temp_dir("pict-matrix");
    let mut rows = 0usize;

    for (idx, line) in lines.filter(|l| !l.trim().is_empty()).enumerate() {
        rows += 1;
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 4, "row: {line}");
        let (feature, state, input_source, edge) = (cols[0], cols[1], cols[2], cols[3]);
        let with_unreached_file = edge == "unreached_file";
        let rep = sample_report(state, with_unreached_file);

        match feature {
            "ignore_diag" => {
                if edge == "typo_or_ambiguous" {
                    assert_eq!(
                        suggest_ignore_scope("input_gaps@12"),
                        Some("input_gap@12".into())
                    );
                    assert_eq!(
                        suggest_ignore_scope("assertion"),
                        Some("assertion_gap".into())
                    );
                } else {
                    assert_eq!(suggest_ignore_scope("input_gap"), None);
                }
            }
            "likely_eq" => {
                let site = Site {
                    id: 1,
                    kind: SiteKind::Rounding {
                        op: RoundingOp::Floor,
                        receiver: "x.abs()".into(),
                        call: (7, 15),
                        method: (8, 13),
                        non_negative: true,
                    },
                    line: 5,
                    column: 9,
                    start: 0,
                    end: 15,
                    text: "x.abs().floor()".into(),
                };
                let floor_trunc =
                    report::rounding_gap_finding("src/lib.rs", &site, Mutation::RoundAlt1, true)
                        .unwrap();
                let eq = floor_trunc
                    .likely_equivalent()
                    .expect("floor<->trunc on non-negative receiver should be likely_equivalent");
                assert!(
                    eq.ignore_comment
                        .contains("// tmt:ignore[input_gap@9:trunc]"),
                    "{}",
                    eq.ignore_comment
                );
                if let Finding::InputGap { add_tests, .. } = &floor_trunc {
                    assert!(
                        add_tests.is_empty(),
                        "likely_equivalent rounding finding should not carry contradictory add_tests"
                    );
                }
                let floor_ceil =
                    report::rounding_gap_finding("src/lib.rs", &site, Mutation::RoundAlt2, true)
                        .unwrap();
                assert!(floor_ceil.likely_equivalent().is_none());
            }
            "markdown" => {
                let text = report::render_text(&rep, false);
                let md = report::render_markdown(&rep, false);
                assert!(md.contains("# Targeted Mutation Report: `demo`"), "{md}");
                if state == "list_mode" {
                    assert!(md.contains("source mutation candidate(s)"), "{md}");
                    assert!(md.contains("`src/lib.rs:10:12`"), "{md}");
                } else {
                    let expected_findings = rep.findings.len();
                    assert!(
                        md.contains(&format!("- **Findings**: {expected_findings} total")),
                        "{md}"
                    );
                    if state == "partial" {
                        assert!(md.contains("Partial evaluation"), "{md}");
                    }
                    if state == "interrupted" {
                        assert!(md.contains("Interrupted"), "{md}");
                    }
                    if with_unreached_file {
                        assert!(text.contains("Unreached file: src/dead.rs"), "{text}");
                        assert!(md.contains("## Unreached Files"), "{md}");
                        assert!(md.contains("`src/dead.rs`"), "{md}");
                    }
                }
            }
            "explain" => {
                let payload = match input_source {
                    "single_json" | "stdin_pipe" => serde_json::to_string(&rep).unwrap(),
                    "workspace_json" => serde_json::json!({
                        "schema_version": 1,
                        "packages": [rep],
                        "errors": [],
                    })
                    .to_string(),
                    "jsonl" => serde_json::json!({
                        "schema_version": 1,
                        "package": "demo",
                        "report": rep,
                    })
                    .to_string(),
                    other => panic!("unexpected InputSource: {other}"),
                };
                let parsed = explain::parse_findings(&payload).unwrap();
                if state == "no_gaps" {
                    assert!(parsed.is_empty());
                    assert!(explain::resolve_finding(&parsed, "input_gap").is_err());
                } else if edge == "typo_or_ambiguous" {
                    assert!(explain::resolve_finding(&parsed, "nonexistent_id").is_err());
                } else {
                    let by_id =
                        explain::resolve_finding(&parsed, "input_gap|src/lib.rs|check|x >= 0|0")
                            .unwrap();
                    let by_site = explain::resolve_finding(&parsed, "src/lib.rs:10:12").unwrap();
                    let by_prefix =
                        explain::resolve_finding(&parsed, "input_gap|src/lib.rs|check").unwrap();
                    assert_eq!(by_id, by_site);
                    assert_eq!(by_id, by_prefix);
                    let rendered = explain::render_explanation_text(by_id);
                    assert!(
                        rendered.contains("// tmt:ignore[input_gap@12]"),
                        "{rendered}"
                    );
                }
            }
            "emit_todos" => {
                let target = dir.join(format!("row_{idx}.rs"));
                if edge == "existing_file_or_symlink" {
                    fs::write(&target, "// existing content\n").unwrap();
                    let res = explain::write_todo_stubs(&target, std::slice::from_ref(&rep));
                    if rep.findings.is_empty() {
                        assert_eq!(res.unwrap(), 0);
                    } else {
                        assert!(res.is_err(), "must refuse to overwrite existing file");
                    }
                    assert_eq!(
                        fs::read_to_string(&target).unwrap(),
                        "// existing content\n"
                    );
                } else {
                    let count =
                        explain::write_todo_stubs(&target, std::slice::from_ref(&rep)).unwrap();
                    assert_eq!(count, rep.findings.len());
                    if count == 0 {
                        assert!(!target.exists(), "must not create empty todo file");
                    } else {
                        let content = fs::read_to_string(&target).unwrap();
                        syn::parse_file(&content)
                            .expect("emitted todo stubs must be syntactically valid Rust");
                    }
                }
            }
            other => panic!("unexpected Feature: {other}"),
        }
    }
    assert!(rows >= 31, "expected at least 31 PICT rows, got {rows}");
}

#[test]
fn explain_prefers_exact_id_over_site_and_reports_ambiguity() {
    let payload = serde_json::json!({
        "package": "demo",
        "findings": [
            {
                "kind": "input_gap",
                "file": "src/lib.rs",
                "line": 10,
                "column": 5,
                "code": "a && b",
                "item": "f",
                "id": "input_gap|src/lib.rs|f|a && b|0",
                "survivors": ["a || b"]
            },
            {
                "kind": "assertion_gap",
                "file": "src/lib.rs",
                "line": 10,
                "column": 5,
                "code": "a && b",
                "item": "f",
                "id": "assertion_gap|src/lib.rs|f|a && b|0",
                "survivors": ["true"],
                "tests": ["t1"]
            }
        ]
    })
    .to_string();
    let parsed = explain::parse_findings(&payload).unwrap();
    // Exact ID resolves unambiguously even when two findings share the same site.
    let exact = explain::resolve_finding(&parsed, "assertion_gap|src/lib.rs|f|a && b|0").unwrap();
    assert_eq!(exact.kind(), "assertion_gap");
    // Shared site is reported as ambiguous.
    let err = explain::resolve_finding(&parsed, "src/lib.rs:10:5").unwrap_err();
    assert!(err.to_string().contains("ambiguous selector"), "{err}");
}

#[cfg(unix)]
#[test]
fn emit_todos_refuses_symlink_target() {
    let dir = temp_dir("symlink-refusal");
    let real = dir.join("real.rs");
    let link = dir.join("link.rs");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let rep = sample_report("normal_gaps", false);
    let err = explain::write_todo_stubs(&link, std::slice::from_ref(&rep)).unwrap_err();
    assert!(
        err.to_string()
            .contains("refusing to overwrite existing path"),
        "{err}"
    );
    assert!(
        !real.exists(),
        "dangling symlink target must not be created"
    );
}

#[test]
fn likely_equivalent_hides_generic_assertion_advice_and_formats_markdown() {
    let mut rep = sample_report("no_gaps", false);
    rep.findings.push(Finding::AssertionGap {
        at: Location {
            file: "src/lib.rs".into(),
            line: 20,
            column: 7,
            code: "x.max(0)".into(),
            item: "clamp".into(),
            id: "assertion_gap|src/lib.rs|clamp|x.max(0)|0".into(),
            ..Default::default()
        },
        survivors: vec!["x.min(0)".into()],
        tests: vec!["t1".into()],
        effects: vec![],
        effects_of: None,
        effects_missing: None,
        witness: None,
        likely_equivalent: Some(LikelyEquivalent {
            reason: "clamped boundary is equivalent".into(),
            ignore_comment: "// tmt:ignore[assertion_gap@7] clamped boundary".into(),
        }),
    });
    let text = report::render_text(&rep, false);
    assert!(
        text.contains("likely equivalent: clamped boundary"),
        "{text}"
    );
    assert!(
        text.contains("suppress with: // tmt:ignore[assertion_gap@7] clamped boundary"),
        "{text}"
    );
    assert!(
        !text.contains("add an assertion on what this code is responsible for"),
        "generic assertion advice should be omitted when likely_equivalent is present:\n{text}"
    );
    let md = report::render_markdown(&rep, false);
    assert!(md.contains("likely equivalent: clamped boundary"), "{md}");
}

#[test]
fn non_negative_rounding_hints_omit_negative_examples() {
    let src = "pub fn round_pos(x: f64) -> f64 { let a = x.abs(); a.round() }\n";
    let found = instrument::discover(src, 0).unwrap();
    let site = found
        .sites
        .iter()
        .find(|s| matches!(s.kind, SiteKind::Rounding { .. }))
        .expect("rounding site");
    let f1 = report::rounding_gap_finding("src/lib.rs", site, Mutation::RoundAlt1, true).unwrap();
    let text = report::render_text(
        &Report {
            package: "p".into(),
            findings: vec![f1],
            ..Report::default()
        },
        false,
    );
    assert!(text.contains("1.5"), "{text}");
    assert!(
        !text.contains("-1.4"),
        "negative example should be omitted:\n{text}"
    );
}

#[test]
fn e2e_ignore_diagnostics_markdown_explain_pipe_and_emit_todos() {
    let dir = temp_dir("e2e-full");
    write_crate(
        &dir,
        "v021_e2e",
        &[
            (
                "src/lib.rs",
                r#"mod dead;

pub fn round_abs(x: f64) -> f64 {
    let a = x.abs();
    // tmt:ignore[input_gaps@5] typo test
    a.floor()
}

pub fn check_pos(x: i32) -> bool {
    // tmt:ignore[input_gap@999] wrong column
    x >= 0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn basic() {
        assert_eq!(round_abs(2.0), 2.0);
        assert!(check_pos(5));
        assert!(!check_pos(-5));
    }
}
"#,
            ),
            (
                "src/dead.rs",
                r#"#[allow(dead_code)]
pub fn never_called(n: i32) -> bool {
    n > 10
}
"#,
            ),
        ],
    );

    // 1. JSON run: verify ignore typo suggestion, available selector hint, likely_equivalent, unreached_files.
    let (code, stdout, stderr) = tmt(&dir, &["--format", "json"]);
    assert_eq!(code, 2, "stderr:\n{stderr}\nstdout:\n{stdout}");
    assert!(
        stderr.contains("did you mean `input_gap@5`?"),
        "expected typo suggestion in stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("available on line 11: input_gap@"),
        "expected available selector hint in stderr:\n{stderr}"
    );
    let json: Value = serde_json::from_str(&stdout).unwrap();
    let unreached_files = json["unreached_files"].as_array().unwrap();
    assert!(
        unreached_files
            .iter()
            .any(|v| v.as_str() == Some("src/dead.rs")),
        "expected src/dead.rs in unreached_files: {json}"
    );
    let findings = json["findings"].as_array().unwrap();
    let rounding_finding = findings
        .iter()
        .find(|f| f["code"].as_str().is_some_and(|c| c.contains("a.floor()")))
        .expect("rounding finding");
    assert!(
        rounding_finding["likely_equivalent"]["ignore_comment"]
            .as_str()
            .is_some_and(|s| s.contains("// tmt:ignore[input_gap@")),
        "expected likely_equivalent on a.floor(): {rounding_finding}"
    );
    let finding_id = rounding_finding["id"].as_str().unwrap().to_string();

    // 2. Pipe JSON into `cargo-tmt explain <ID>` via stdin.
    let mut child = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .args(["explain", &finding_id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(stdout.as_bytes())
        .unwrap();
    let explain_out = common::wait_within_limit(child).unwrap();
    assert!(
        explain_out.status.success(),
        "explain stderr: {}",
        String::from_utf8_lossy(&explain_out.stderr)
    );
    let explain_text = String::from_utf8(explain_out.stdout).unwrap();
    assert!(explain_text.contains(&finding_id), "{explain_text}");
    assert!(
        explain_text.contains("likely equivalent:"),
        "{explain_text}"
    );
    assert!(
        explain_text.contains("suppress: // tmt:ignore[input_gap@"),
        "{explain_text}"
    );

    // 3. Markdown + `--emit-todos` to a new file.
    let todo_file = dir.join("generated_todos.rs");
    let (md_code, md_out, md_err) = tmt(
        &dir,
        &[
            "--format",
            "markdown",
            "--emit-todos",
            todo_file.to_str().unwrap(),
        ],
    );
    assert_eq!(md_code, 2, "stderr:\n{md_err}");
    assert!(
        md_out.contains("# Targeted Mutation Report: `v021_e2e`"),
        "{md_out}"
    );
    assert!(md_out.contains("## Summary by File"), "{md_out}");
    assert!(md_out.contains("## Unreached Files"), "{md_out}");
    assert!(md_out.contains("`src/dead.rs`"), "{md_out}");
    assert!(todo_file.exists(), "todo file should be created");
    let todo_src = fs::read_to_string(&todo_file).unwrap();
    syn::parse_file(&todo_src).expect("emitted Rust todo file must parse cleanly");

    // 4. Re-running `--emit-todos` against the existing file must fail without overwriting.
    let (dup_code, _, dup_err) = tmt(&dir, &["--emit-todos", todo_file.to_str().unwrap()]);
    assert_eq!(dup_code, 1, "expected refusal exit 1, stderr:\n{dup_err}");
    assert!(
        dup_err.contains("refusing to overwrite existing path"),
        "{dup_err}"
    );
    assert_eq!(fs::read_to_string(&todo_file).unwrap(), todo_src);
}

#[test]
fn mutation_scoped_ignore_hides_floor_to_trunc_without_hiding_floor_to_ceil() {
    let dir = temp_dir("e2e-mutation-ignore");
    write_crate(
        &dir,
        "v021_mut_ignore",
        &[(
            "src/lib.rs",
            r#"pub fn round_abs(x: f64) -> f64 {
    let a = x.abs();
    // tmt:ignore[input_gap@5:trunc] receiver is non-negative (floor == trunc)
    a.floor()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn integer_only() {
        assert_eq!(round_abs(2.0), 2.0);
    }
}
"#,
        )],
    );
    let (code, stdout, stderr) = tmt(&dir, &["--format", "json"]);
    assert_eq!(
        code, 2,
        "floor->ceil must remain reported as a gap; stderr:\n{stderr}\nstdout:\n{stdout}"
    );
    let json: Value = serde_json::from_str(&stdout).unwrap();
    let findings = json["findings"].as_array().unwrap();
    let survivors: Vec<&str> = findings
        .iter()
        .flat_map(|f| f["survivors"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect();
    assert!(
        survivors.iter().any(|s| s.contains(".ceil()")),
        "expected floor->ceil to remain unhidden: {survivors:?}"
    );
    assert!(
        !survivors.iter().any(|s| s.contains(".trunc()")),
        "expected floor->trunc to be suppressed by :trunc: {survivors:?}"
    );
}

#[test]
fn non_negative_analysis_handles_same_name_rebind_and_signed_cast() {
    let src = r#"
pub struct Custom;
impl Custom {
    pub fn abs(&self) -> f64 { -1.25 }
}
pub fn f(x: f64, c: Custom) -> f64 {
    let v = x.abs();
    let v = v;
    let keep = v.floor();
    let custom_abs = c.abs().floor();
    let signed_cast = ((255_u8 as i8) as f64 / 2.0).floor();
    let unsigned_cast = ((255_u8 as u16) as f64 / 2.0).floor();
    keep + custom_abs + signed_cast + unsigned_cast
}
"#;
    let found = instrument::discover(src, 0).unwrap();
    let flags: Vec<(String, bool)> = found
        .sites
        .iter()
        .filter_map(|s| match &s.kind {
            SiteKind::Rounding {
                receiver,
                non_negative,
                ..
            } => Some((receiver.clone(), *non_negative)),
            _ => None,
        })
        .collect();
    assert_eq!(
        flags,
        vec![
            ("v".to_string(), true),
            ("c.abs()".to_string(), false),
            ("((255_u8 as i8) as f64 / 2.0)".to_string(), false),
            ("((255_u8 as u16) as f64 / 2.0)".to_string(), true),
        ]
    );
}

#[test]
fn explain_reports_total_survivor_count_and_sanitizes_unknown_kind() {
    let payload = serde_json::json!({
        "package": "demo",
        "findings": [
            {
                "kind": "custom\nFAKE_HEADER",
                "file": "src/lib.rs",
                "line": 12,
                "column": 5,
                "code": "x >= 100",
                "item": "f",
                "id": "custom|src/lib.rs|f|x >= 100|0",
                "survivors": ["x >= 101", "x >= 102"],
                "survivor_count": 42,
                "add_tests": ["`x` = 100"],
                "likely_equivalent": {
                    "reason": "demo reason",
                    "ignore_comment": "// tmt:ignore[input_gap@5] demo"
                }
            }
        ]
    })
    .to_string();
    let parsed = explain::parse_findings(&payload).unwrap();
    let found = explain::resolve_finding(&parsed, "custom|src/lib.rs|f|x >= 100|0").unwrap();
    let text = explain::render_explanation_text(found);
    assert!(
        text.starts_with("custom FAKE_HEADER  src/lib.rs:12:5\n"),
        "unknown kind must be inline-sanitized:\n{text}"
    );
    assert!(
        text.contains("survivors (42 total, showing 2):"),
        "expected total survivor_count in explain:\n{text}"
    );
    assert!(text.contains("(+40 more)"), "{text}");
    assert!(
        !text.contains("add test:"),
        "likely_equivalent finding should not print contradictory add_tests:\n{text}"
    );
}

#[test]
fn workspace_markdown_shows_interrupted_banner_with_completed_packages() {
    let rep = sample_report("no_gaps", false);
    let md = report::render_workspace_markdown(&[rep], &[], false, true);
    assert!(
        md.contains("Interrupted") && md.contains("# Targeted Mutation Report: `demo`"),
        "{md}"
    );
}

#[cfg(unix)]
#[test]
fn explain_stdin_wait_terminates_promptly_on_sigterm() {
    use std::os::unix::process::ExitStatusExt as _;
    use std::time::{Duration, Instant};

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    let mut child = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .args(["explain", "any_id"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Keep stdin open so explain blocks reading from the pipe, then send SIGTERM.
    let _held_stdin = child.stdin.take();
    std::thread::sleep(Duration::from_millis(100));
    let rc = unsafe { kill(child.id() as i32, 15) };
    assert_eq!(rc, 0, "failed to send SIGTERM to explain process");
    // A hang never ends; the limit only has to be far beyond a loaded machine.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(
                status.signal(),
                Some(15),
                "expected explain to terminate via SIGTERM (signal 15), got {status:?}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "explain hung on stdin after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn mutation_filter_matches_replacement_suffix_and_emit_todos_escapes_braces() {
    let parsed = targeted_mutation::baseline::parse_line_ignores(
        "// tmt:ignore[input_gap@5:trunc] only trunc\nx.trunc().floor()\n",
    );
    let dir = parsed.directives.get(&2).unwrap();
    assert!(dir.matches_finding("input_gap", 5, &["x.trunc().trunc()".to_string()]));
    assert!(
        !dir.matches_finding("input_gap", 5, &["x.trunc().ceil()".to_string()]),
        ":trunc must not suppress replacement to .ceil() when receiver contains .trunc()"
    );

    let mut rep = sample_report("normal_gaps", false);
    rep.findings[0].at_mut().file = "src/check{old}.rs".into();
    let stubs = explain::render_todo_stubs(&[rep]).unwrap();
    assert!(
        stubs.contains(
            "todo!(\"{}\", \"tmt: input_gap [input_gap|src/lib.rs|check|x >= 0|0] at src/check{old}.rs:10:12\");"
        ),
        "braces in file paths must not be interpolated by todo! format string:\n{stubs}"
    );
    syn::parse_file(&stubs).expect("stub with braces in filename must parse cleanly");
}
