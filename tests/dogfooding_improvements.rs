//! Integration and PICT-driven tests for baseline reasons, selective `// tmt:ignore[kind]`,
//! and `--exclude-file` / `exclude_file`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;
use targeted_mutation::{baseline, report, scope};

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

fn temp_crate(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("dogfood-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"dogfood_{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    dir
}

#[test]
fn pict_suppression_and_exclusion_matrix() {
    let table = include_str!("data/dogfooding.pict.tsv");
    let mut rows = table.lines();
    let header = rows.next().expect("header");
    assert_eq!(
        header,
        "ExcludeFile\tInlineIgnore\tBaselineEntry\tFindingKind"
    );

    let mut count = 0usize;
    for line in rows {
        if line.trim().is_empty() {
            continue;
        }
        count += 1;
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 4, "row: {line}");
        let (exclude_mode, inline_mode, baseline_mode, kind) = (cols[0], cols[1], cols[2], cols[3]);

        let file_path = "src/features/sample.rs";
        let exclude_patterns: Vec<String> = match exclude_mode {
            "none" => vec![],
            "exact" => vec!["src/features/sample.rs".into()],
            "glob_star" => vec!["src/features/*.rs".into()],
            "glob_doublestar" => vec!["src/**/sample.rs".into()],
            other => panic!("unexpected ExcludeFile: {other}"),
        };
        let excluded = scope::matches_any_glob(&exclude_patterns, file_path);
        assert_eq!(excluded, exclude_mode != "none", "row: {line}");
        if excluded {
            continue;
        }

        let other_kind = match kind {
            "input_gap" => "assertion_gap",
            "assertion_gap" => "survivor",
            "survivor" => "input_gap",
            other => panic!("unexpected FindingKind: {other}"),
        };
        let comment = match inline_mode {
            "none" => "".to_string(),
            "all" => "// tmt:ignore reason".to_string(),
            "matching_kind" => format!("// tmt:ignore[{kind}] reason"),
            "other_kind" => format!("// tmt:ignore[{other_kind}] reason"),
            "unknown_kind" => "// tmt:ignore[no_such_kind] reason".to_string(),
            other => panic!("unexpected InlineIgnore: {other}"),
        };
        let source = format!("fn f() {{\n    let x = 1; {comment}\n}}\n");
        let ignores = baseline::line_ignores(&source);
        let inline_suppressed = ignores
            .get(&2)
            .is_some_and(|ignore| ignore.matches_kind(kind));
        let expect_inline = matches!(inline_mode, "all" | "matching_kind");
        assert_eq!(inline_suppressed, expect_inline, "row: {line}");

        let id = format!("{kind}|{file_path}|f|x > 0|0");
        let finding = match kind {
            "input_gap" => report::Finding::InputGap {
                at: report::Location {
                    file: file_path.into(),
                    line: 2,
                    column: 5,
                    code: "x > 0".into(),
                    item: "f".into(),
                    id: id.clone(),
                    ..Default::default()
                },
                survivors: vec!["`x >= 0`".into()],
                survivor_count: 1,
                add_tests: vec![],
                observed: None,
                tests: vec![],
                verified: true,
                likely_equivalent: None,
            },
            "assertion_gap" => report::Finding::AssertionGap {
                at: report::Location {
                    file: file_path.into(),
                    line: 2,
                    column: 5,
                    code: "x > 0".into(),
                    item: "f".into(),
                    id: id.clone(),
                    ..Default::default()
                },
                survivors: vec!["`!(x > 0)`".into()],
                tests: vec!["t".into()],
                effects: vec![],
                effects_of: None,
                effects_missing: None,
                witness: None,
                likely_equivalent: None,
            },
            "survivor" => report::Finding::Survivor {
                at: report::Location {
                    file: file_path.into(),
                    line: 2,
                    column: 5,
                    code: "x > 0".into(),
                    item: "f".into(),
                    id: id.clone(),
                    ..Default::default()
                },
                survivors: vec!["`!(x > 0)`".into()],
                witness: None,
                change_since: None,
                advice: None,
                likely_equivalent: None,
            },
            other => panic!("unexpected FindingKind: {other}"),
        };

        let tmp =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("pict-baseline-{count}.json"));
        let baseline_suppressed = match baseline_mode {
            "none" => false,
            "legacy_string" => {
                fs::write(
                    &tmp,
                    serde_json::json!({"version": 2, "findings": [id]}).to_string(),
                )
                .unwrap();
                baseline::load(&tmp).unwrap().knows_in_package("", &finding)
            }
            "object_with_reason" => {
                fs::write(
                    &tmp,
                    serde_json::json!({
                        "version": 3,
                        "findings": [{"id": id, "reason": "documented"}]
                    })
                    .to_string(),
                )
                .unwrap();
                baseline::load(&tmp).unwrap().knows_in_package("", &finding)
            }
            "object_empty_reason" => {
                fs::write(
                    &tmp,
                    serde_json::json!({
                        "version": 3,
                        "findings": [{"id": id, "reason": ""}]
                    })
                    .to_string(),
                )
                .unwrap();
                baseline::load(&tmp).unwrap().knows_in_package("", &finding)
            }
            "unmatched" => {
                fs::write(
                    &tmp,
                    serde_json::json!({
                        "version": 3,
                        "findings": [{"id": "different|id", "reason": "other"}]
                    })
                    .to_string(),
                )
                .unwrap();
                baseline::load(&tmp).unwrap().knows_in_package("", &finding)
            }
            other => panic!("unexpected BaselineEntry: {other}"),
        };
        let _ = fs::remove_file(&tmp);
        let expect_baseline = matches!(
            baseline_mode,
            "legacy_string" | "object_with_reason" | "object_empty_reason"
        );
        assert_eq!(baseline_suppressed, expect_baseline, "row: {line}");
    }
    assert!(count >= 20, "expected full PICT matrix, got {count} rows");
}

#[test]
fn e2e_baseline_preserves_reasons_and_selective_ignore_filters_kind() {
    let dir = temp_crate("baseline_and_ignore");
    fs::write(
        dir.join("src/lib.rs"),
        r#"
pub fn check(age: u32) -> bool {
    age >= 18 // tmt:ignore[input_gap] boundary is covered elsewhere
}

pub fn other(x: u32) -> bool {
    x >= 10
}

#[test]
fn tests() {
    assert!(!check(17));
    assert!(check(20));
    assert!(!other(5));
    assert!(other(20));
}
"#,
    )
    .unwrap();

    let baseline_path = dir.join("tmt-baseline.json");
    let (code, stdout, stderr) = tmt(
        &dir,
        &[
            "--json",
            "--quiet",
            "--write-baseline",
            baseline_path.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 2, "stderr:\n{stderr}\nstdout:\n{stdout}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    let findings = report["findings"].as_array().unwrap();
    // `check`'s input_gap was suppressed by `// tmt:ignore[input_gap]`, while `other` remains.
    assert_eq!(findings.len(), 1, "findings: {findings:?}");
    assert_eq!(findings[0]["code"], "x >= 10");

    // Verify structured baseline written with version 3 and empty reason.
    let mut bl: Value = serde_json::from_str(&fs::read_to_string(&baseline_path).unwrap()).unwrap();
    assert_eq!(bl["version"], 3);
    assert_eq!(bl["findings"].as_array().unwrap().len(), 1);
    assert_eq!(bl["findings"][0]["kind"], "input_gap");
    assert_eq!(bl["findings"][0]["code"], "x >= 10");
    assert_eq!(bl["findings"][0]["reason"], "");

    // Fill in a reason, re-run `--write-baseline`, and confirm the reason is preserved.
    bl["findings"][0]["reason"] = serde_json::json!("accepted for now");
    fs::write(&baseline_path, serde_json::to_string_pretty(&bl).unwrap()).unwrap();

    let (code2, _, stderr2) = tmt(
        &dir,
        &[
            "--json",
            "--quiet",
            "--write-baseline",
            baseline_path.to_str().unwrap(),
        ],
    );
    assert_eq!(code2, 2, "stderr:\n{stderr2}");
    let bl2: Value = serde_json::from_str(&fs::read_to_string(&baseline_path).unwrap()).unwrap();
    assert_eq!(bl2["findings"][0]["reason"], "accepted for now");

    // Loading the structured baseline suppresses the finding and exits 0.
    let (code3, stdout3, stderr3) = tmt(
        &dir,
        &[
            "--json",
            "--quiet",
            "--baseline",
            baseline_path.to_str().unwrap(),
        ],
    );
    assert_eq!(code3, 0, "stderr:\n{stderr3}\nstdout:\n{stdout3}");
    let report3: Value = serde_json::from_str(&stdout3).unwrap();
    assert!(report3["findings"].as_array().unwrap().is_empty());
}

#[test]
fn e2e_exclude_file_skips_matching_modules_and_root_file_safely() {
    let dir = temp_crate("exclude_file");
    fs::create_dir_all(dir.join("src/generated")).unwrap();
    fs::write(
        dir.join("src/generated/sample.rs"),
        r#"
pub fn generated_gap(x: u32) -> bool {
    x >= 100
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("src/kept.rs"),
        r#"
pub fn kept_gap(y: u32) -> bool {
    y >= 10
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        r#"
pub mod generated {
    pub mod sample;
}
pub mod kept;

pub fn root_gap(z: u32) -> bool {
    z >= 50
}

#[test]
fn tests() {
    assert!(!generated::sample::generated_gap(1));
    assert!(generated::sample::generated_gap(200));
    assert!(!kept::kept_gap(1));
    assert!(kept::kept_gap(20));
    assert!(!root_gap(1));
    assert!(root_gap(100));
}
"#,
    )
    .unwrap();

    // Exclude generated/** and src/lib.rs (root_file): only src/kept.rs should be reported,
    // and runtime injection into root_file must still work.
    let (code, stdout, stderr) = tmt(
        &dir,
        &[
            "--json",
            "--quiet",
            "--exclude-file",
            "src/generated/**",
            "--exclude-file",
            "src/lib.rs",
        ],
    );
    assert_eq!(code, 2, "stderr:\n{stderr}\nstdout:\n{stdout}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    let findings = report["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "findings: {findings:?}");
    assert_eq!(findings[0]["file"], "src/kept.rs");
    assert_eq!(
        report["analysis"]["exclude_files"],
        serde_json::json!(["src/generated/**", "src/lib.rs"])
    );

    // Excluding every file exits 0 with `evaluation: "no_sites"`.
    let (code_all, stdout_all, stderr_all) =
        tmt(&dir, &["--json", "--quiet", "--exclude-file", "src/**"]);
    assert_eq!(code_all, 0, "stderr:\n{stderr_all}\nstdout:\n{stdout_all}");
    let report_all: Value = serde_json::from_str(&stdout_all).unwrap();
    assert_eq!(report_all["evaluation"], "no_sites");
    assert_eq!(report_all["sites"], 0);
}

#[test]
fn e2e_unmatched_exclude_file_does_not_mask_build_failure() {
    let dir = temp_crate("exclude_unmatched_build_err");
    fs::write(dir.join("src/empty.rs"), "pub struct EmptyMod;\n").unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "pub mod empty;\npub struct Empty;\n",
    )
    .unwrap();
    fs::write(
        dir.join("build.rs"),
        "fn main() { panic!(\"intentional build script failure\"); }\n",
    )
    .unwrap();

    // Unmatched pattern still runs the build and fails.
    let (code, _, stderr) = tmt(&dir, &["--quiet", "--exclude-file", "src/absent.rs"]);
    assert_eq!(code, 1, "expected build failure, stderr:\n{stderr}");

    // Partial exclusion that leaves `src/lib.rs` included still runs the build and fails.
    let (code_partial, _, stderr_partial) =
        tmt(&dir, &["--quiet", "--exclude-file", "src/empty.rs"]);
    assert_eq!(
        code_partial, 1,
        "expected build failure on partial exclude, stderr:\n{stderr_partial}"
    );
}
