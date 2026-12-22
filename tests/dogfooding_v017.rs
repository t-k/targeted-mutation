//! Integration and PICT-driven tests for v0.17.0 dogfooding fixes:
//! - ISSUE-001: Explicit `--lines` validation and workspace-relative path resolution
//! - ISSUE-002: Partial / empty-scope `--write-baseline` preserves out-of-scope entries & reasons
//! - ISSUE-003: `--since` notice when only integration tests changed
//! - ISSUE-004: Package-scoped baselines reject cross-package misapplication
//! - ISSUE-005: Normal analysis counts rebuild-only witness candidates in `mutants_not_built`
//! - ISSUE-006: Workspace analysis works with shared and per-package baselines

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

fn temp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("dogfood-v017-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn create_two_pkg_workspace(name: &str) -> PathBuf {
    let ws = temp_dir(name);
    fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/pricing\", \"crates/returns\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for pkg in ["pricing", "returns"] {
        let dir = ws.join("crates").join(pkg);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{pkg}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        fs::write(
            dir.join("src/lib.rs"),
            r#"// Module header comment (no mutation sites on line 1)
pub mod discounts;

pub fn free_shipping(subtotal: u32) -> bool {
    subtotal >= 5000
}

#[test]
fn shipping_tests() {
    assert!(!free_shipping(1000));
    assert!(free_shipping(8000));
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("src/discounts.rs"),
            r#"pub fn vip_discount(points: u32) -> bool {
    points >= 100
}

#[test]
fn discount_tests() {
    assert!(!vip_discount(10));
    assert!(vip_discount(200));
}
"#,
        )
        .unwrap();
    }
    ws
}

#[test]
fn pict_dogfooding_v017_matrix() {
    let table = include_str!("data/dogfooding_v017.pict.tsv");
    let mut rows = table.lines();
    let header = rows.next().expect("header");
    assert_eq!(
        header,
        "ExecutionMode\tLineScope\tBaselineMode\tAnalysisMode"
    );

    let make_finding = |id: &str, file: &str, line: usize, code: &str| report::Finding::InputGap {
        at: report::Location {
            file: file.into(),
            line,
            column: 5,
            code: code.into(),
            item: "f".into(),
            id: id.into(),
            ..Default::default()
        },
        survivors: vec!["`x > 0`".into()],
        survivor_count: 1,
        add_tests: vec![],
        observed: None,
        tests: vec![],
        verified: true,
        likely_equivalent: None,
    };

    let mut count = 0usize;
    for row in rows {
        if row.trim().is_empty() {
            continue;
        }
        count += 1;
        let cols: Vec<&str> = row.split('\t').collect();
        assert_eq!(cols.len(), 4, "row: {row}");
        let (exec_mode, line_scope, baseline_mode, analysis_mode) =
            (cols[0], cols[1], cols[2], cols[3]);

        // 1. Validate line spec parsing & scope matching semantics.
        match line_scope {
            "none" => {}
            "valid_pkg_rel" => {
                let (file, range) = scope::parse_line_spec("src/lib.rs:5").unwrap();
                assert_eq!((file.as_str(), range), ("src/lib.rs", (5, 5)));
            }
            "valid_ws_rel" => {
                let (file, range) = scope::parse_line_spec("crates/pricing/src/lib.rs:5").unwrap();
                assert_eq!(
                    (file.as_str(), range),
                    ("crates/pricing/src/lib.rs", (5, 5))
                );
            }
            "missing_file" => {
                let (file, _) = scope::parse_line_spec("src/missing.rs").unwrap();
                assert_eq!(file, "src/missing.rs");
            }
            "out_of_range" => {
                let (_, range) = scope::parse_line_spec("src/lib.rs:999").unwrap();
                assert!(range.0 > scope::line_count("fn f() {}\n"));
            }
            "valid_no_sites" => {
                let (_, range) = scope::parse_line_spec("src/lib.rs:1").unwrap();
                assert!(range.0 <= scope::line_count("// comment\nfn f() {}\n"));
            }
            other => panic!("unexpected LineScope: {other}"),
        }

        // 2. Validate baseline loading, cross-package rejection, and partial merge invariants.
        let tmp = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("pict-v017-bl-{count}.json"));
        let f_lib = make_finding("id-lib", "src/lib.rs", 5, "subtotal >= 5000");
        let f_disc = make_finding("id-disc", "src/discounts.rs", 2, "points >= 100");
        match baseline_mode {
            "none" => {}
            "read_same_pkg" => {
                baseline::write_scoped(
                    &tmp,
                    "pricing",
                    "crates/pricing/",
                    std::slice::from_ref(&f_lib),
                    None,
                    Some("pricing"),
                )
                .unwrap();
                let loaded = baseline::load(&tmp).unwrap();
                assert!(loaded.validate_for_package("pricing", &tmp).is_ok());
                assert!(loaded.knows_in_package("pricing", &f_lib));
            }
            "read_other_pkg" => {
                assert_eq!(exec_mode, "single_pkg");
                baseline::write_scoped(
                    &tmp,
                    "pricing",
                    "crates/pricing/",
                    std::slice::from_ref(&f_lib),
                    None,
                    Some("pricing"),
                )
                .unwrap();
                let loaded = baseline::load(&tmp).unwrap();
                assert!(loaded.validate_for_package("returns", &tmp).is_err());
                assert!(!loaded.knows_in_package("returns", &f_lib));
            }
            "read_shared_ws" => {
                baseline::write_scoped(
                    &tmp,
                    "pricing",
                    "crates/pricing/",
                    std::slice::from_ref(&f_lib),
                    None,
                    None,
                )
                .unwrap();
                let loaded = baseline::load(&tmp).unwrap();
                assert!(loaded.validate_for_package("pricing", &tmp).is_ok());
                assert!(loaded.validate_for_package("returns", &tmp).is_ok());
                assert!(loaded.knows_in_package("pricing", &f_lib));
                assert!(!loaded.knows_in_package("returns", &f_lib));
            }
            "write_full" => {
                let summary = baseline::write_scoped(
                    &tmp,
                    "pricing",
                    "crates/pricing/",
                    &[f_lib.clone(), f_disc.clone()],
                    None,
                    (exec_mode == "single_pkg").then_some("pricing"),
                )
                .unwrap();
                assert_eq!(summary.written, 2);
            }
            "write_partial_merge" => {
                baseline::write_scoped(
                    &tmp,
                    "pricing",
                    "crates/pricing/",
                    &[f_lib.clone(), f_disc.clone()],
                    None,
                    Some("pricing"),
                )
                .unwrap();
                let mut sc = scope::Scope::default();
                sc.add("crates/pricing/src/discounts.rs", (1, usize::MAX));
                let partial = baseline::PartialScope {
                    scope: Some(&sc),
                    exclude_files: &[],
                    exclude_base_dir: None,
                    exclude_allowed_root: None,
                    preserve_all_existing: false,
                };
                let summary = baseline::write_scoped(
                    &tmp,
                    "pricing",
                    "crates/pricing/",
                    &[],
                    Some(&partial),
                    Some("pricing"),
                )
                .unwrap();
                assert_eq!(summary.preserved, 1, "row: {row}");
                assert_eq!(summary.removed, 1, "row: {row}");
                assert_eq!(summary.written, 1, "row: {row}");
                let loaded = baseline::load(&tmp).unwrap();
                assert!(loaded.knows_in_package("pricing", &f_lib));
                assert!(!loaded.knows_in_package("pricing", &f_disc));
            }
            "write_empty_scope" => {
                baseline::write_scoped(
                    &tmp,
                    "pricing",
                    "crates/pricing/",
                    std::slice::from_ref(&f_lib),
                    None,
                    Some("pricing"),
                )
                .unwrap();
                let partial = baseline::PartialScope {
                    scope: None,
                    exclude_files: &[],
                    exclude_base_dir: None,
                    exclude_allowed_root: None,
                    preserve_all_existing: true,
                };
                let summary = baseline::write_scoped(
                    &tmp,
                    "pricing",
                    "crates/pricing/",
                    &[],
                    Some(&partial),
                    Some("pricing"),
                )
                .unwrap();
                assert_eq!(summary.preserved, 1, "row: {row}");
                assert_eq!(summary.written, 1, "row: {row}");
            }
            other => panic!("unexpected BaselineMode: {other}"),
        }
        let _ = fs::remove_file(&tmp);

        // 3. Validate report rendering / evaluation invariants for AnalysisMode.
        match analysis_mode {
            "normal" | "rebuild" => {}
            "normal_with_rebuild_candidates" => {
                let mut rep = report::Report {
                    package: "pricing".into(),
                    sites: 1,
                    mutants_run: 1,
                    mutants_killed: 1,
                    mutants_not_built: 1,
                    ..Default::default()
                };
                rep.evaluation = Some(report::Evaluation::Partial);
                let text = report::render_text(&rep, false);
                assert!(text.contains("--rebuild runs them"), "row: {row}\n{text}");
                assert!(text.contains("partial evaluation"), "row: {row}\n{text}");
            }
            "since_test_only" => {
                let rep = report::Report {
                    package: "checkout".into(),
                    unassessed_test_changes: vec!["tests/checkout.rs".into()],
                    ..Default::default()
                };
                let text = report::render_text(&rep, false);
                assert!(
                    text.contains("tests/checkout.rs") && text.contains("cargo tmt -p checkout"),
                    "row: {row}\n{text}"
                );
            }
            other => panic!("unexpected AnalysisMode: {other}"),
        }
    }
    assert!(count >= 30, "expected full PICT matrix, got {count} rows");
}

#[test]
fn e2e_issue_001_lines_validation_and_workspace_relative_paths() {
    let ws = create_two_pkg_workspace("issue001");

    // Non-existent file -> exit 1.
    let (code, _, stderr) = tmt(&ws, &["-p", "pricing", "--lines", "src/lbi.rs", "--quiet"]);
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(
        stderr.contains("did not match any file"),
        "stderr: {stderr}"
    );

    // Out-of-range line -> exit 1.
    let (code, _, stderr) = tmt(
        &ws,
        &["-p", "pricing", "--lines", "src/lib.rs:999", "--quiet"],
    );
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(stderr.contains("out of range"), "stderr: {stderr}");

    // Existing file & valid line with no mutation sites -> exit 0, evaluation: no_sites.
    let (code, stdout, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--lines",
            "src/lib.rs:1",
            "--format",
            "json",
            "--quiet",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    let rep: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(rep["evaluation"], "no_sites");

    // Workspace-relative path works for both single-package and workspace runs.
    let (code, stdout, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--lines",
            "crates/pricing/src/lib.rs:5",
            "--format",
            "json",
            "--quiet",
        ],
    );
    assert_eq!(code, 2, "stderr: {stderr}\nstdout: {stdout}");
    let rep: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(rep["findings"].as_array().unwrap().len(), 1);

    let (code, stdout, stderr) = tmt(
        &ws,
        &[
            "--workspace",
            "--lines",
            "crates/pricing/src/lib.rs:5",
            "--format",
            "json",
            "--quiet",
        ],
    );
    assert_eq!(code, 2, "stderr: {stderr}\nstdout: {stdout}");
    let rep: Value = serde_json::from_str(&stdout).unwrap();
    let pkgs = rep["packages"].as_array().unwrap();
    assert_eq!(pkgs.len(), 2);

    // Workspace run with unmatched selector -> exit 1 before building.
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "--workspace",
            "--lines",
            "crates/pricing/src/does_not_exist.rs:1",
            "--quiet",
        ],
    );
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(
        stderr.contains("did not match any file in the selected workspace packages"),
        "stderr: {stderr}"
    );
}

#[test]
fn e2e_issue_002_partial_and_empty_write_baseline_preserves_out_of_scope() {
    let ws = create_two_pkg_workspace("issue002");
    let bl_path = ws.join("pricing-baseline.json");

    // Full run writes both `src/lib.rs` and `src/discounts.rs` findings.
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--write-baseline",
            bl_path.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 2, "stderr: {stderr}");

    // Annotate the `src/lib.rs` entry with a reason.
    let mut bl: Value = serde_json::from_str(&fs::read_to_string(&bl_path).unwrap()).unwrap();
    assert_eq!(bl["package"], "pricing");
    let entries = bl["findings"].as_array_mut().unwrap();
    assert_eq!(entries.len(), 2, "entries: {entries:?}");
    for entry in entries.iter_mut() {
        if entry["file"] == "src/lib.rs" {
            entry["reason"] = Value::String("reviewed boundary".into());
        }
    }
    fs::write(&bl_path, serde_json::to_string_pretty(&bl).unwrap()).unwrap();

    // Partial run scoped only to `src/discounts.rs` preserves `src/lib.rs` and its reason.
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--lines",
            "src/discounts.rs",
            "--write-baseline",
            bl_path.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 2, "stderr: {stderr}");
    let after_partial: Value =
        serde_json::from_str(&fs::read_to_string(&bl_path).unwrap()).unwrap();
    let entries = after_partial["findings"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "entries: {entries:?}");
    let lib_entry = entries.iter().find(|e| e["file"] == "src/lib.rs").unwrap();
    assert_eq!(lib_entry["reason"], "reviewed boundary");

    // Empty-site scope (`src/lib.rs:1` comment line) preserves all existing entries.
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--lines",
            "src/lib.rs:1",
            "--write-baseline",
            bl_path.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let after_empty: Value = serde_json::from_str(&fs::read_to_string(&bl_path).unwrap()).unwrap();
    assert_eq!(after_empty["findings"].as_array().unwrap().len(), 2);
}

#[test]
fn e2e_issue_003_since_integration_test_only_change_reports_notice() {
    let dir = temp_dir("issue003");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::create_dir_all(dir.join("tests")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"checkout\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "pub fn accepts_coupon(code: &str) -> bool {\n    code.starts_with(\"SAVE-\")\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("tests/checkout.rs"),
        "#[test]\nfn rejects_prefix() {\n    assert!(!checkout::accepts_coupon(\"PRE-SAVE-1\"));\n    assert!(checkout::accepts_coupon(\"SAVE-1\"));\n}\n",
    )
    .unwrap();

    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
        &["config", "commit.gpgsign", "false"][..],
        &["add", "."][..],
        &["commit", "-q", "-m", "initial"][..],
    ] {
        let out = common::git_command(&dir)
            .args(args)
            .output_within_limit()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed: {out:?}");
    }

    // Weaken only the integration test.
    fs::write(
        dir.join("tests/checkout.rs"),
        "#[test]\nfn rejects_prefix() {\n    assert!(!checkout::accepts_coupon(\"WELCOME-1\"));\n    assert!(checkout::accepts_coupon(\"SAVE-1\"));\n}\n",
    )
    .unwrap();

    let (code, stdout, stderr) = tmt(&dir, &["--since", "HEAD", "--format", "json", "--quiet"]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    let rep: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(rep["evaluation"], "no_sites");
    assert_eq!(
        rep["unassessed_test_changes"],
        serde_json::json!(["tests/checkout.rs"])
    );

    let (code, text, stderr) = tmt(&dir, &["--since", "HEAD", "--quiet"]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {text}");
    assert!(
        text.contains("tests/checkout.rs") && text.contains("cargo tmt -p checkout"),
        "text:\n{text}"
    );
}

#[test]
fn e2e_issue_004_and_006_package_scoped_and_workspace_baselines() {
    let ws = create_two_pkg_workspace("issue004_006");
    let pricing_bl = ws.join("pricing-only.json");
    let ws_bl = ws.join("workspace.json");

    // 1. Write single-package baseline for `pricing`.
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--write-baseline",
            pricing_bl.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 2, "stderr: {stderr}");

    // 2. Passing `pricing`'s single-package baseline to `returns` fails with exit 1.
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "-p",
            "returns",
            "--baseline",
            pricing_bl.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(
        stderr.contains("is for package `pricing`, not `returns`"),
        "stderr: {stderr}"
    );

    // 3. Passing `pricing`'s baseline to `pricing` suppresses findings and names baseline + package.
    let (code, text, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--baseline",
            pricing_bl.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {text}");
    assert!(text.contains("2 findings suppressed"), "text:\n{text}");
    assert!(
        text.contains("for package `pricing`") && text.contains("pricing-only.json"),
        "text:\n{text}"
    );

    // 4. Workspace `--write-baseline` writes both packages into a shared file.
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "--workspace",
            "--write-baseline",
            ws_bl.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 2, "stderr: {stderr}");
    let shared: Value = serde_json::from_str(&fs::read_to_string(&ws_bl).unwrap()).unwrap();
    assert!(shared.get("package").is_none(), "shared: {shared:#}");
    assert_eq!(shared["findings"].as_array().unwrap().len(), 4);

    // 5. Workspace `--baseline` suppresses all findings across both packages (JSONL & SARIF).
    let (code, jsonl, stderr) = tmt(
        &ws,
        &[
            "--workspace",
            "--baseline",
            ws_bl.to_str().unwrap(),
            "--format",
            "jsonl",
            "--quiet",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {jsonl}");
    assert_eq!(jsonl.lines().count(), 2);

    // 6. Per-package `baseline` in `tmt.toml` works under `--workspace`.
    fs::write(
        ws.join("tmt.toml"),
        "[package.pricing]\nbaseline = \"pricing-only.json\"\n",
    )
    .unwrap();
    let (code, stdout, stderr) = tmt(&ws, &["--workspace", "--format", "json", "--quiet"]);
    assert_eq!(code, 2, "stderr: {stderr}\nstdout: {stdout}");
    let rep: Value = serde_json::from_str(&stdout).unwrap();
    let pkgs = rep["packages"].as_array().unwrap();
    let pricing_rep = pkgs.iter().find(|p| p["package"] == "pricing").unwrap();
    let returns_rep = pkgs.iter().find(|p| p["package"] == "returns").unwrap();
    assert_eq!(pricing_rep["findings"].as_array().unwrap().len(), 0);
    assert_eq!(pricing_rep["suppressed"], 2);
    assert_eq!(returns_rep["findings"].as_array().unwrap().len(), 2);
}

#[test]
fn e2e_issue_005_normal_analysis_counts_rebuild_only_witness_candidates() {
    let dir = temp_dir("issue005");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"fees\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        r#"pub fn marketplace_fee(amount: u64, bps: u64) -> u64 {
    (amount * bps) / 10_000
}

#[test]
fn exact_multiple() {
    assert_eq!(marketplace_fee(10_000, 125), 125);
}
"#,
    )
    .unwrap();

    // Confirm `--list` finds a `requires_rebuild: true` candidate on line 2.
    let (code, list_out, stderr) = tmt(
        &dir,
        &[
            "--lines",
            "src/lib.rs:2",
            "--list",
            "--format",
            "json",
            "--quiet",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let list_json: Value = serde_json::from_str(&list_out).unwrap();
    let rebuild_count = list_json["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["requires_rebuild"] == true)
        .count();
    assert!(rebuild_count >= 1, "list: {list_json:#}");

    // Normal analysis on line 2 reports `mutants_not_built >= rebuild_count` and partial/incomplete evaluation.
    let (code, stdout, stderr) = tmt(
        &dir,
        &["--lines", "src/lib.rs:2", "--format", "json", "--quiet"],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    let rep: Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        rep["mutants_not_built"].as_u64().unwrap() as usize >= rebuild_count,
        "report: {rep:#}"
    );
    assert_eq!(rep["evaluation"], "partial", "report: {rep:#}");
}

#[test]
fn review_hardening_traversal_v1_protection_and_unscoped_baseline_merge() {
    let ws = create_two_pkg_workspace("review_hardening");

    // 1. `--lines` rejects path traversal escaping above the workspace root.
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--lines",
            "../../../../crates/pricing/src/lib.rs:5",
            "--quiet",
        ],
    );
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(
        stderr.contains("did not match any file"),
        "stderr: {stderr}"
    );

    // 2. `--lines` rejects symlinks pointing outside the workspace root.
    #[cfg(unix)]
    {
        let outside = temp_dir("review_hardening_outside").join("secret.rs");
        fs::write(&outside, "pub fn secret() -> bool { true }\n").unwrap();
        let link = ws.join("crates/pricing/src/escape.rs");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let (code, _, stderr) = tmt(
            &ws,
            &["-p", "pricing", "--lines", "src/escape.rs:1", "--quiet"],
        );
        assert_eq!(code, 1, "stderr: {stderr}");
        let _ = fs::remove_file(&link);
    }

    // 3. Partial `--write-baseline` refuses to overwrite a legacy v1 fingerprint baseline.
    let v1_path = ws.join("legacy-v1.json");
    let v1_content = "[\"input_gap\\tsrc/lib.rs\\tsubtotal >= 5000\\t`subtotal > 5000`\"]\n";
    fs::write(&v1_path, v1_content).unwrap();
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--lines",
            "src/lib.rs:1",
            "--write-baseline",
            v1_path.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(stderr.contains("legacy v1"), "stderr: {stderr}");
    assert_eq!(fs::read_to_string(&v1_path).unwrap(), v1_content);

    // 4. Partially updating a baseline containing unscoped legacy v3 entries does not lock
    //    the file to a single package, and preserves line-less entries on narrow line scopes.
    let shared_legacy = ws.join("shared-legacy-v3.json");
    fs::write(
        &shared_legacy,
        serde_json::json!({
            "version": 3,
            "findings": [{
                "id": "legacy-unscoped-id",
                "file": "src/lib.rs",
                "code": "other >= 1",
                "reason": "kept for other pkg"
            }]
        })
        .to_string(),
    )
    .unwrap();
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--lines",
            "src/discounts.rs:2",
            "--write-baseline",
            shared_legacy.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 2, "stderr: {stderr}");
    let updated: Value =
        serde_json::from_str(&fs::read_to_string(&shared_legacy).unwrap()).unwrap();
    assert!(
        updated.get("package").is_none(),
        "must remain shared when unscoped entries are preserved: {updated:#}"
    );
    assert!(
        updated["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["id"] == "legacy-unscoped-id" && e["reason"] == "kept for other pkg"),
        "updated: {updated:#}"
    );

    // 5. A narrow line-range partial update preserves existing entries even if their saved line
    //    overlaps the narrowed range (protects shifted findings and their reasons).
    let shifted_bl = ws.join("shifted-line.json");
    fs::write(
        &shifted_bl,
        serde_json::json!({
            "version": 3,
            "package": "pricing",
            "findings": [{
                "id": "shifted-entry-id",
                "package": "pricing",
                "workspace_file": "crates/pricing/src/lib.rs",
                "file": "src/lib.rs",
                "line": 1,
                "code": "moved >= 10",
                "reason": "do not drop on narrow line scope"
            }]
        })
        .to_string(),
    )
    .unwrap();
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--lines",
            "src/lib.rs:1",
            "--write-baseline",
            shifted_bl.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let after_shifted: Value =
        serde_json::from_str(&fs::read_to_string(&shifted_bl).unwrap()).unwrap();
    assert!(
        after_shifted["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["id"] == "shifted-entry-id"
                && e["reason"] == "do not drop on narrow line scope"),
        "after_shifted: {after_shifted:#}"
    );

    // 6. A stale lock file left behind on disk does not block subsequent baseline writes.
    let stale_lock = ws.join(".shifted-line.json.tmt-lock");
    fs::write(&stale_lock, b"stale").unwrap();
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--lines",
            "src/lib.rs:1",
            "--write-baseline",
            shifted_bl.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
}

/// A baseline without packages may be shared by the members of a workspace: a full
/// analysis of one member that rewrites it keeps the entries (and their reasons) that
/// may be another member's, and does not pin the file to the member written. Where the
/// package is the workspace's only member, the same rewrite moves the entries to it.
#[test]
fn a_full_rewrite_for_one_member_keeps_a_shared_baseline_for_the_others() {
    let ws = create_two_pkg_workspace("shared_unscoped_full");
    let shared = ws.join("shared.json");
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "--workspace",
            "--write-baseline",
            shared.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 2, "stderr: {stderr}");
    let written: Value = serde_json::from_str(&fs::read_to_string(&shared).unwrap()).unwrap();
    let mut ids: Vec<String> = written["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids.dedup();
    assert!(!ids.is_empty());
    // The file as a team kept it before entries had packages: reasons, no packages.
    let unscoped = |extra: &str| {
        let mut findings: Vec<Value> = ids
            .iter()
            .map(|id| serde_json::json!({"id": id, "reason": "reviewed"}))
            .collect();
        findings.push(serde_json::json!({"id": extra, "reason": "kept for another member"}));
        serde_json::json!({"version": 3, "findings": findings}).to_string()
    };
    fs::write(&shared, unscoped("elsewhere")).unwrap();

    let (code, _, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--baseline",
            shared.to_str().unwrap(),
            "--write-baseline",
            shared.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let rewritten: Value = serde_json::from_str(&fs::read_to_string(&shared).unwrap()).unwrap();
    assert!(rewritten.get("package").is_none(), "{rewritten:#}");
    let entries = rewritten["findings"].as_array().unwrap();
    for id in ids.iter().map(String::as_str).chain(["elsewhere"]) {
        assert!(
            entries
                .iter()
                .any(|e| e["id"] == id && e.get("package").is_none() && e["reason"] != ""),
            "{id} lost its entry without a package: {rewritten:#}"
        );
    }
    // Each finding of the package has an entry of its own, with the reason it matched.
    let mut written: Vec<&str> = entries
        .iter()
        .filter(|e| e["package"] == "pricing")
        .map(|e| {
            assert_eq!(e["reason"], "reviewed", "{rewritten:#}");
            e["id"].as_str().unwrap()
        })
        .collect();
    written.sort_unstable();
    assert_eq!(written, ids, "{rewritten:#}");
    // The other member still uses the file, and its findings are still known.
    let (code, text, stderr) = tmt(
        &ws,
        &[
            "-p",
            "returns",
            "--baseline",
            shared.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {text}");

    // The only member of its workspace owns every entry without a package.
    fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/pricing\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(&shared, unscoped("resolved")).unwrap();
    let (code, _, stderr) = tmt(
        &ws,
        &[
            "-p",
            "pricing",
            "--baseline",
            shared.to_str().unwrap(),
            "--write-baseline",
            shared.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let migrated: Value = serde_json::from_str(&fs::read_to_string(&shared).unwrap()).unwrap();
    assert_eq!(migrated["package"], "pricing", "{migrated:#}");
    let entries = migrated["findings"].as_array().unwrap();
    let mut moved: Vec<&str> = entries
        .iter()
        .map(|e| {
            assert_eq!(e["package"], "pricing", "{migrated:#}");
            assert_eq!(e["reason"], "reviewed", "{migrated:#}");
            e["id"].as_str().unwrap()
        })
        .collect();
    moved.sort_unstable();
    assert_eq!(moved, ids, "{migrated:#}");
    assert!(
        !entries.iter().any(|e| e["id"] == "resolved"),
        "{migrated:#}"
    );
    let _ = fs::remove_dir_all(&ws);
}
