//! Integration, PICT-driven, and E2E tests for v0.22.1 cross-language dogfooding improvements:
//! - Cargo manifest (`Cargo.toml`) file path diagnostic pointing to its parent directory
//! - Actionable empty-scope / zero-sites / zero-candidates diagnostic notes in text and Markdown

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::fixture_command;
use targeted_mutation::report::{
    self, Analysis, Candidate, CandidateEdit, Evaluation, Location, Report, Shard, SkipReason,
    SkippedSite,
};

fn tmt(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let output = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("dogfood-v022-1-{name}"));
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

fn sample_candidate() -> Candidate {
    Candidate {
        what: "x > 0".into(),
        into: "x >= 0".into(),
        requires_rebuild: false,
        edits: vec![CandidateEdit {
            file: "src/lib.rs".into(),
            line: 1,
            column: 25,
            start: 24,
            end: 29,
            before: "x > 0".into(),
            replacement: "x >= 0".into(),
        }],
    }
}

#[test]
fn pict_v022_1_empty_scope_diagnostics_matrix() {
    let table = include_str!("data/dogfooding_v022_1.pict.tsv");
    let mut rows = 0usize;
    for line in table.lines().skip(1) {
        if line.trim().is_empty() {
            continue;
        }
        rows += 1;
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 4, "unexpected PICT row: {line}");
        let (mode, format, scope_filters, skipped_mode) = (cols[0], cols[1], cols[2], cols[3]);

        let analysis = match scope_filters {
            "none" => Analysis::default(),
            "since_only" => Analysis {
                since: Some("main".into()),
                ..Analysis::default()
            },
            "lines_and_exclude" => Analysis {
                lines: vec!["src/lib.rs:1-5".into()],
                exclude_files: vec!["src/gen.rs".into()],
                ..Analysis::default()
            },
            "shard_only" => Analysis {
                shard: Some(Shard {
                    index: 2,
                    count: 4,
                    round_robin: false,
                }),
                ..Analysis::default()
            },
            "all_four" => Analysis {
                since: Some("HEAD~1".into()),
                lines: vec!["src/lib.rs:1".into()],
                exclude_files: vec!["src/other.rs".into()],
                shard: Some(Shard {
                    index: 0,
                    count: 2,
                    round_robin: true,
                }),
                ..Analysis::default()
            },
            other => panic!("unknown ScopeFilters: {other}"),
        };

        let skipped = match skipped_mode {
            "empty" => Vec::new(),
            "nonempty" => vec![SkippedSite {
                at: Location {
                    file: "src/bad.rs".into(),
                    line: 1,
                    column: 1,
                    code: String::new(),
                    item: String::new(),
                    id: String::new(),
                },
                end_line: 1,
                end_column: 1,
                reason: SkipReason::UnparseableSource,
                diagnostic: Some("syntax error".into()),
            }],
            other => panic!("unknown Skipped: {other}"),
        };

        let mut report = Report {
            package: "demo".into(),
            analysis,
            skipped,
            ..Report::default()
        };
        match mode {
            "run_no_sites" => {
                report.evaluation = Some(Evaluation::NoSites);
            }
            "list_empty" => {
                report.mutants = Some(Vec::new());
            }
            "list_nonempty" => {
                report.mutants = Some(vec![sample_candidate()]);
            }
            other => panic!("unknown Mode: {other}"),
        }

        let rendered = match (mode, format) {
            ("run_no_sites", "text") => report::render_text(&report, false),
            ("list_empty" | "list_nonempty", "text") => report::render_list_text(&report),
            (_, "markdown") => report::render_markdown(&report, false),
            (_, "markdown_summary") => report::render_markdown_summary(&report, false),
            _ => panic!("unknown Format: {format}"),
        };

        match mode {
            "list_nonempty" => {
                assert!(
                    !rendered.contains("no source candidates")
                        && !rendered.contains("No source candidates")
                        && !rendered.contains("no mutable Rust")
                        && !rendered.contains("No mutable Rust"),
                    "non-empty list must not emit empty-candidates note (row: {line}):\n{rendered}"
                );
            }
            "run_no_sites" => {
                if scope_filters == "none" {
                    assert!(
                        rendered.contains("this package's targets"),
                        "expected target-empty diagnostic (row: {line}):\n{rendered}"
                    );
                } else {
                    assert!(
                        rendered.contains("matched the active scope"),
                        "expected active-scope diagnostic (row: {line}):\n{rendered}"
                    );
                    if scope_filters == "since_only" {
                        assert!(rendered.contains("--since main"), "row: {line}\n{rendered}");
                    }
                    if scope_filters == "lines_and_exclude" {
                        assert!(
                            rendered.contains("--lines") && rendered.contains("--exclude-file"),
                            "row: {line}\n{rendered}"
                        );
                    }
                    if scope_filters == "shard_only" {
                        assert!(rendered.contains("--shard 2/4"), "row: {line}\n{rendered}");
                    }
                    if scope_filters == "all_four" {
                        assert!(
                            rendered.contains("--since HEAD~1")
                                && rendered.contains("--lines")
                                && rendered.contains("--exclude-file")
                                && rendered.contains("--shard 0/2"),
                            "row: {line}\n{rendered}"
                        );
                    }
                }
            }
            "list_empty" => {
                if scope_filters != "none" {
                    assert!(
                        rendered.contains("matched the active scope"),
                        "expected active-scope list diagnostic (row: {line}):\n{rendered}"
                    );
                } else if skipped_mode == "nonempty" {
                    assert!(
                        rendered.contains("see skipped entries"),
                        "expected skipped-entries list diagnostic (row: {line}):\n{rendered}"
                    );
                } else {
                    assert!(
                        rendered.contains("this package's targets"),
                        "expected target-empty list diagnostic (row: {line}):\n{rendered}"
                    );
                }
            }
            _ => unreachable!(),
        }
    }
    assert!(rows >= 12, "expected full PICT matrix, got {rows} rows");
}

#[test]
fn empty_scope_note_sanitizes_control_chars_and_backticks() {
    let report = Report {
        package: "demo".into(),
        analysis: Analysis {
            since: Some("main\n\x1b[31m`evil`".into()),
            ..Analysis::default()
        },
        evaluation: Some(Evaluation::NoSites),
        ..Report::default()
    };
    let text = report::render_text(&report, false);
    assert!(
        !text.contains('\x1b') && text.contains("--since main"),
        "expected sanitized text:\n{text}"
    );
    let md = report::render_markdown(&report, false);
    assert!(
        !md.contains('\x1b') && md.contains("`` --since main `evil` ``"),
        "expected safe markdown code span:\n{md}"
    );
}

#[test]
fn manifest_file_argument_points_to_parent_directory() {
    let dir = temp_dir("manifest-arg");
    write_crate(
        &dir,
        "manifest_demo",
        &[(
            "src/lib.rs",
            "pub fn ok(x: i32) -> bool { x > 0 }\n#[test] fn t() { assert!(!ok(0)); assert!(ok(1)); }\n",
        )],
    );
    let manifest = dir.join("Cargo.toml");

    // Single-package invocation with path/to/Cargo.toml.
    let (code, _out, err) = tmt(&manifest, &["--no-config", "--list"]);
    assert_eq!(code, 1, "manifest path must fail; stderr={err}");
    assert!(
        err.contains("is a Cargo manifest file, not a directory")
            && err.contains(&format!(
                "pass its parent directory `{}` instead",
                dir.display()
            ))
            && !err.contains("--lines"),
        "expected parent-directory hint for Cargo.toml, got:\n{err}"
    );

    // Workspace invocation with path/to/Cargo.toml.
    let (ws_code, _ws_out, ws_err) = tmt(&manifest, &["--no-config", "--workspace", "--list"]);
    assert_eq!(
        ws_code, 1,
        "workspace manifest path must fail; stderr={ws_err}"
    );
    assert!(
        ws_err.contains("is a Cargo manifest file, not a directory")
            && ws_err.contains(&format!(
                "pass its parent directory `{}` instead",
                dir.display()
            )),
        "expected parent-directory hint in workspace mode, got:\n{ws_err}"
    );

    // Bare relative `Cargo.toml` falls back to `.` as parent directory.
    let bare_output = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .current_dir(&dir)
        .args(["Cargo.toml", "--no-config", "--list"])
        .output()
        .unwrap();
    assert_eq!(bare_output.status.code(), Some(1));
    let bare_err = String::from_utf8(bare_output.stderr).unwrap();
    assert!(
        bare_err.contains("is a Cargo manifest file, not a directory")
            && bare_err.contains("pass its parent directory `.` instead"),
        "expected `.` parent hint for bare Cargo.toml, got:\n{bare_err}"
    );

    // Regular `.rs` file still keeps the `--lines` guidance.
    let (rs_code, _rs_out, rs_err) = tmt(&dir.join("src/lib.rs"), &["--no-config", "--list"]);
    assert_eq!(rs_code, 1);
    assert!(
        rs_err.contains("is a file, not a Cargo package directory")
            && rs_err.contains("--lines <path-relative-to-package-or-workspace>"),
        "regular Rust file should preserve --lines hint, got:\n{rs_err}"
    );
}

#[test]
fn cli_zero_sites_and_zero_list_candidates_emit_actionable_notes() {
    let dir = temp_dir("zero-sites");
    write_crate(
        &dir,
        "empty_demo",
        &[(
            "src/lib.rs",
            "/// Documentation-only crate with no mutable sites.\npub struct Marker;\n",
        )],
    );

    // `--list` on a crate with zero mutable Rust sites.
    let (list_code, list_out, list_err) = tmt(&dir, &["--no-config", "--list"]);
    assert_eq!(list_code, 0, "stderr={list_err}");
    assert!(
        list_out.contains("empty_demo: 0 source candidates")
            && list_out
                .contains("(no mutable Rust source candidates found in this package's targets)"),
        "expected target-empty list note, got:\n{list_out}"
    );

    // `--list --format markdown` on zero candidates.
    let (md_list_code, md_list_out, md_list_err) =
        tmt(&dir, &["--no-config", "--list", "--format", "markdown"]);
    assert_eq!(md_list_code, 0, "stderr={md_list_err}");
    assert!(
        md_list_out.contains("**0** source mutation candidate(s).")
            && md_list_out.contains(
                "> No mutable Rust source candidates were found in this package's targets."
            ),
        "expected markdown empty list note, got:\n{md_list_out}"
    );

    // `--list --lines src/lib.rs:1-1` reports the active scope filter.
    let (scoped_list_code, scoped_list_out, scoped_list_err) = tmt(
        &dir,
        &["--no-config", "--list", "--lines", "src/lib.rs:1-1"],
    );
    assert_eq!(scoped_list_code, 0, "stderr={scoped_list_err}");
    assert!(
        scoped_list_out.contains("(no source candidates matched the active scope: --lines)"),
        "expected active-scope list note, got:\n{scoped_list_out}"
    );

    // Normal run with `--lines src/lib.rs:1-1` hits `Evaluation::NoSites` and explains why.
    let (run_code, run_out, run_err) = tmt(&dir, &["--no-config", "--lines", "src/lib.rs:1-1"]);
    assert_eq!(run_code, 0, "stderr={run_err}");
    assert!(
        run_out.contains("(no mutation sites matched the active scope: --lines)"),
        "expected active-scope NoSites note in text output, got:\n{run_out}"
    );

    let (md_run_code, md_run_out, md_run_err) = tmt(
        &dir,
        &[
            "--no-config",
            "--lines",
            "src/lib.rs:1-1",
            "--format",
            "markdown",
        ],
    );
    assert_eq!(md_run_code, 0, "stderr={md_run_err}");
    assert!(
        md_run_out.contains("> **No mutation sites** matched the active scope (`--lines`)."),
        "expected active-scope NoSites note in markdown output, got:\n{md_run_out}"
    );
}
