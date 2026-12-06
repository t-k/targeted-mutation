//! Integration and PICT-driven tests for v0.18.0 dogfooding fixes:
//! - ISSUE-001: SIGTERM cooperative shutdown (also tested in `interrupt_and_baseline_timeout.rs`)
//! - ISSUE-002: `// tmt:ignore` column selectors (`@COL`, `kind@COL`), unknown/empty & unused warnings
//! - ISSUE-003: Logical operator (`&&` / `||`) span reported at operator line & column
//! - ISSUE-004: Non-package directory & file target argument diagnostics with `--lines` hints
//! - ISSUE-005: Config unknown-key error includes `cargo-tmt` version; baseline timeout names `--baseline-timeout`

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;
use targeted_mutation::baseline::{self, IgnoreWarning};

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
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("dogfood-v018-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn pict_dogfooding_v018_ignore_matrix() {
    let table = include_str!("data/dogfooding_v018.pict.tsv");
    let mut rows = 0usize;
    for (idx, line) in table.lines().enumerate().skip(1) {
        if line.trim().is_empty() {
            continue;
        }
        rows += 1;
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 4, "row {idx}: {line}");
        let (placement, scope, finding_kind, multiple_on_line) =
            (cols[0], cols[1], cols[2], cols[3] == "true");

        let other_kind = match finding_kind {
            "input_gap" => "assertion_gap",
            "assertion_gap" => "survivor",
            "survivor" => "input_gap",
            other => panic!("unexpected finding_kind: {other}"),
        };
        let target_col = 18usize;
        let other_col = 32usize;

        let directive_text = match scope {
            "all" => "// tmt:ignore intentional".to_string(),
            "kind_match" => format!("// tmt:ignore[{finding_kind}] intentional"),
            "kind_other" => format!("// tmt:ignore[{other_kind}] intentional"),
            "col_match" => format!("// tmt:ignore[@{target_col}] intentional"),
            "col_other" => format!("// tmt:ignore[@{other_col}] intentional"),
            "kind_col_match" => format!("// tmt:ignore[{finding_kind}@{target_col}] intentional"),
            "kind_col_mismatch" => {
                format!("// tmt:ignore[{other_kind}@{target_col}] intentional")
            }
            "unknown_token" => "// tmt:ignore[boundary] intentional".to_string(),
            "empty_list" => "// tmt:ignore[] intentional".to_string(),
            other => panic!("unexpected scope: {other}"),
        };

        let (source, code_line) = match placement {
            "standalone" => (format!("{directive_text}\nlet x = a || b;\n"), 2usize),
            "inline" => (format!("let x = a || b; {directive_text}\n"), 1usize),
            "both" => (
                format!("{directive_text}\nlet x = a || b; {directive_text}\n"),
                2usize,
            ),
            other => panic!("unexpected placement: {other}"),
        };

        let parsed = baseline::parse_line_ignores(&source);
        let dir = parsed.directives.get(&code_line);
        let expected_match_target =
            matches!(scope, "all" | "kind_match" | "col_match" | "kind_col_match");
        let expected_match_other_col = matches!(scope, "all" | "kind_match" | "col_other");

        assert_eq!(
            dir.is_some_and(|d| d.matches(finding_kind, target_col)),
            expected_match_target,
            "row {idx} ({line}) target col match mismatch"
        );
        if multiple_on_line {
            assert_eq!(
                dir.is_some_and(|d| d.matches(finding_kind, other_col)),
                expected_match_other_col,
                "row {idx} ({line}) second col match mismatch"
            );
        }

        match scope {
            "unknown_token" => {
                assert!(
                    parsed.warnings.iter().any(|w| matches!(
                        w,
                        IgnoreWarning::InvalidToken { token, .. } if token == "boundary"
                    )),
                    "row {idx}: expected InvalidToken warning, got {:?}",
                    parsed.warnings
                );
            }
            "empty_list" => {
                assert!(
                    parsed
                        .warnings
                        .iter()
                        .any(|w| matches!(w, IgnoreWarning::EmptyScope { .. })),
                    "row {idx}: expected EmptyScope warning, got {:?}",
                    parsed.warnings
                );
            }
            _ => {
                assert!(
                    parsed.warnings.is_empty(),
                    "row {idx}: unexpected warnings {:?}",
                    parsed.warnings
                );
            }
        }
    }
    assert!(
        rows >= 27,
        "expected at least 27 PICT rows to execute, got {rows}"
    );
}

#[test]
fn multiline_and_singleline_logic_chains_report_operator_locations_and_column_ignore() {
    let pkg = temp_dir("logic-spans");
    fs::create_dir_all(pkg.join("src")).unwrap();
    fs::write(
        pkg.join("Cargo.toml"),
        "[package]\nname = \"logic_spans\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let base_src = r#"pub fn multi(a: bool, b: bool, c: bool) -> bool {
    a
        || b
        || c
}

pub fn single(a: bool, b: bool, c: bool) -> bool {
    a || b || c
}

#[test]
fn smoke() {
    assert!(!multi(false, false, false));
    assert!(!single(false, false, false));
}
"#;
    fs::write(pkg.join("src/lib.rs"), base_src).unwrap();

    let (code, stdout, stderr) = tmt(&pkg, &["--no-config", "--json"]);
    assert_eq!(code, 2, "expected surviving gaps; stderr={stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    let findings = report["findings"].as_array().unwrap();

    // Multiline `a\n || b\n || c`: the two `||` operators are on lines 3 and 4, not both on line 2.
    let multi_lines: Vec<u64> = findings
        .iter()
        .filter(|f| f["item"].as_str() == Some("multi"))
        .map(|f| f["line"].as_u64().unwrap())
        .collect();
    assert!(
        multi_lines.contains(&3) && multi_lines.contains(&4),
        "expected multiline `||` findings on lines 3 and 4, got {multi_lines:?} (all={findings:?})"
    );
    assert!(
        !multi_lines.contains(&2),
        "expected no `||` finding pinned to `a` on line 2, got {multi_lines:?}"
    );

    // Singleline `a || b || c`: two `||` findings on line 8 at distinct columns.
    let mut single_cols: Vec<u64> = findings
        .iter()
        .filter(|f| f["item"].as_str() == Some("single") && f["line"].as_u64() == Some(8))
        .map(|f| f["column"].as_u64().unwrap())
        .collect();
    single_cols.sort_unstable();
    single_cols.dedup();
    assert_eq!(
        single_cols.len(),
        2,
        "expected two distinct columns for `a || b || c` on line 8, got {single_cols:?}"
    );

    // Suppress only the first `||` column on line 8 using `// tmt:ignore[@COL]`.
    let first_col = single_cols[0];
    let second_col = single_cols[1];
    let ignored_src = base_src.replace(
        "    a || b || c",
        &format!("    a || b || c // tmt:ignore[@{first_col}] ignore first operator only"),
    );
    fs::write(pkg.join("src/lib.rs"), ignored_src).unwrap();

    let (code2, stdout2, stderr2) = tmt(&pkg, &["--no-config", "--json"]);
    assert_eq!(
        code2, 2,
        "second operator should still survive; stderr={stderr2}"
    );
    let report2: Value = serde_json::from_str(&stdout2).unwrap();
    let remaining_single_cols: Vec<u64> = report2["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["item"].as_str() == Some("single") && f["line"].as_u64() == Some(8))
        .map(|f| f["column"].as_u64().unwrap())
        .collect();
    assert!(
        !remaining_single_cols.contains(&first_col),
        "column {first_col} should be suppressed; remaining={remaining_single_cols:?}"
    );
    assert!(
        remaining_single_cols.contains(&second_col),
        "column {second_col} should remain reported; remaining={remaining_single_cols:?}"
    );
}

#[test]
fn ignore_warnings_for_unknown_empty_and_unused_on_evaluated_lines() {
    let pkg = temp_dir("ignore-warnings");
    fs::create_dir_all(pkg.join("src")).unwrap();
    fs::write(
        pkg.join("Cargo.toml"),
        "[package]\nname = \"ignore_warn\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        pkg.join("src/lib.rs"),
        r#"pub fn killed_fn(x: i32) -> bool {
    x > 0 // tmt:ignore stale ignore on a killed line
}

pub fn unknown_scope(x: i32) -> bool {
    x > 10 // tmt:ignore[boundary] unknown rule name
}

pub fn empty_scope(x: i32) -> bool {
    x > 20 // tmt:ignore[] empty list
}

#[test]
fn tests() {
    assert!(!killed_fn(-1));
    assert!(!killed_fn(0));
    assert!(killed_fn(1));
    assert!(unknown_scope(100));
    assert!(empty_scope(100));
}
"#,
    )
    .unwrap();

    let (code, _stdout, stderr) = tmt(&pkg, &["--no-config", "--json"]);
    assert_eq!(
        code, 2,
        "unknown/empty ignores should not suppress gaps; stderr={stderr}"
    );
    assert!(
        stderr.contains("unknown `tmt:ignore` scope `boundary`"),
        "expected unknown scope warning, got:\n{stderr}"
    );
    assert!(
        stderr.contains("empty `tmt:ignore[]` scope"),
        "expected empty scope warning, got:\n{stderr}"
    );
    assert!(
        stderr.contains("src/lib.rs:2: `tmt:ignore` matched no findings on an evaluated line"),
        "expected unused ignore warning on killed line 2, got:\n{stderr}"
    );

    // Scoping to line 6 only must NOT emit an unused-ignore warning for out-of-scope line 2.
    let (_code_scoped, _stdout_scoped, stderr_scoped) =
        tmt(&pkg, &["--no-config", "--lines", "src/lib.rs:6", "--json"]);
    assert!(
        !stderr_scoped.contains("src/lib.rs:2: `tmt:ignore` matched no findings"),
        "out-of-scope line 2 must not trigger unused-ignore warning:\n{stderr_scoped}"
    );

    // `--source-only` (which evaluates `rebuild_sites`) must also emit the unused-ignore warning.
    let (_code_so, _stdout_so, stderr_so) = tmt(&pkg, &["--no-config", "--source-only", "--json"]);
    assert!(
        stderr_so.contains("src/lib.rs:2: `tmt:ignore` matched no findings on an evaluated line"),
        "expected unused ignore warning under --source-only, got:\n{stderr_so}"
    );
}

#[test]
fn file_argument_and_subdirectory_diagnostics() {
    // 1. Single-package crate: file arg fails with relative `--lines` hint (not raw abs path);
    //    subdir emits note.
    let single = temp_dir("single-subdir");
    fs::create_dir_all(single.join("src/nested")).unwrap();
    fs::write(
        single.join("Cargo.toml"),
        "[package]\nname = \"single_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        single.join("src/lib.rs"),
        "pub fn ok(x: i32) -> bool { x > 0 }\n#[test] fn t() { assert!(!ok(0)); assert!(ok(1)); }\n",
    )
    .unwrap();

    let abs_file = single.join("src/lib.rs");
    let (file_code, _file_out, file_err) = tmt(&abs_file, &["--no-config", "--list"]);
    assert_eq!(file_code, 1, "file path should fail; stderr={file_err}");
    assert!(
        file_err.contains("is a file, not a Cargo package directory")
            && file_err.contains("--lines <path-relative-to-package-or-workspace>"),
        "expected file diagnostic with relative --lines hint, got:\n{file_err}"
    );
    assert!(
        !file_err.contains(&format!("--lines {}", abs_file.display())),
        "must not suggest passing an absolute path to --lines:\n{file_err}"
    );

    let (sub_code, _sub_out, sub_err) = tmt(&single.join("src/nested"), &["--no-config", "--list"]);
    assert_eq!(
        sub_code, 0,
        "single-pkg subdir still resolves package; stderr={sub_err}"
    );
    assert!(
        sub_err.contains("has no Cargo.toml") && sub_err.contains("--lines"),
        "expected subdir note with --lines hint, got:\n{sub_err}"
    );

    // 2. Root-package + nested workspace member: subdir of nested member must suggest the
    //    innermost package (`nested_member`), not the root package.
    let ws = temp_dir("ws-subdir");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"root_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\nmembers = [\"crates/nested_member\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("src/lib.rs"),
        "pub fn r(x: i32) -> bool { x > 0 }\n",
    )
    .unwrap();
    let member = ws.join("crates/nested_member");
    fs::create_dir_all(member.join("src")).unwrap();
    fs::write(
        member.join("Cargo.toml"),
        "[package]\nname = \"nested_member\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        member.join("src/lib.rs"),
        "pub fn f(x: i32) -> bool { x > 0 }\n",
    )
    .unwrap();

    let (ws_code, _ws_out, ws_err) = tmt(&member.join("src"), &["--no-config", "--list"]);
    assert_eq!(
        ws_code, 1,
        "workspace member subdir should fail; stderr={ws_err}"
    );
    assert!(
        ws_err.contains("subdirectory of package `nested_member`")
            && ws_err.contains("--package nested_member")
            && ws_err.contains("--lines"),
        "expected innermost member hint, got:\n{ws_err}"
    );

    // 3. Newline in file name must be sanitized to a single line in diagnostics.
    #[cfg(unix)]
    {
        let tricky = single.join("dir\nfake-line.rs");
        fs::write(&tricky, "// file\n").unwrap();
        let (tricky_code, _tricky_out, tricky_err) = tmt(&tricky, &["--no-config", "--list"]);
        assert_eq!(tricky_code, 1);
        assert_eq!(
            tricky_err.trim().lines().count(),
            1,
            "newline in path must be sanitized to one line:\n{tricky_err}"
        );
    }
}

#[test]
fn unknown_config_key_includes_cargo_tmt_version() {
    let pkg = temp_dir("config-version");
    fs::create_dir_all(pkg.join("src")).unwrap();
    fs::write(
        pkg.join("Cargo.toml"),
        "[package]\nname = \"cfg_ver\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(pkg.join("src/lib.rs"), "pub fn f() -> bool { true }\n").unwrap();
    fs::write(
        pkg.join("tmt.toml"),
        "future_flag_from_newer_version = true\n",
    )
    .unwrap();

    let (code, _out, err) = tmt(&pkg, &["--list"]);
    assert_eq!(code, 1, "unknown key must fail; stderr={err}");
    let expected_ver = format!("cargo-tmt v{}", env!("CARGO_PKG_VERSION"));
    assert!(
        err.contains("unknown field") && err.contains(&expected_ver),
        "expected unknown field error with `{expected_ver}`, got:\n{err}"
    );

    // Also verify `[package.<name>]` unknown key includes the version.
    fs::write(
        pkg.join("tmt.toml"),
        "[package.cfg_ver]\nfuture_member_key = true\n",
    )
    .unwrap();
    let (pkg_code, _pkg_out, pkg_err) = tmt(&pkg, &["--list"]);
    assert_eq!(
        pkg_code, 1,
        "unknown package key must fail; stderr={pkg_err}"
    );
    assert!(
        pkg_err.contains("unknown field") && pkg_err.contains(&expected_ver),
        "expected package unknown field error with `{expected_ver}`, got:\n{pkg_err}"
    );
}
