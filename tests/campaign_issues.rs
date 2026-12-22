mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;

fn package(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if path.exists() {
        fs::remove_dir_all(&path).unwrap();
    }
    fs::create_dir_all(path.join("src")).unwrap();
    write(
        &path,
        "Cargo.toml",
        "[package]\nname = \"campaign-example\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[workspace]\n",
    );
    write(
        &path,
        "src/lib.rs",
        "pub fn value() -> u32 { 9 }\n#[test] fn exact_value() { assert_eq!(value(), 9); }\n",
    );
    path
}

fn write(path: &Path, relative: &str, content: &str) {
    let path = path.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn command(path: &Path, args: &[&str]) -> Command {
    let mut command = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"));
    command.arg(path).args(args);
    command
}

fn json(run: &Output, code: i32) -> Value {
    assert_eq!(
        run.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    serde_json::from_slice(&run.stdout).unwrap()
}

#[cfg(unix)]
fn wrapper(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    write(path, "wrap", contents);
    fs::set_permissions(path.join("wrap"), fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn checkpoint_reuses_only_the_same_campaign_context() {
    let path = package("checkpoint-cli");
    let args = [
        "--source-only",
        "--lines",
        "src/lib.rs:1",
        "--checkpoint",
        "--quiet",
        "--json",
    ];
    let run = || command(&path, &args).output_within_limit().unwrap();
    let mut first = json(&run(), 0);
    // How long it took is the one thing that two runs do not have in common.
    first.as_object_mut().unwrap().remove("timings").unwrap();
    let checkpoint_path = first["analysis"]["checkpoint"].as_str().unwrap();
    let events = || {
        fs::read_to_string(checkpoint_path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let recorded = events();
    assert_eq!(recorded.last().unwrap()["event"], "campaign_completed");
    assert!(
        recorded
            .iter()
            .any(|row| row["event"] == "outcome" && row["phase"] == "source")
    );

    // Simulate interruption after candidate outcomes but before the final campaign marker.
    let mut incomplete = fs::read_to_string(checkpoint_path).unwrap();
    let last = incomplete.trim_end().rfind('\n').unwrap() + 1;
    incomplete.truncate(last);
    incomplete.push_str("{\"event\":\"campaign_com");
    fs::write(checkpoint_path, incomplete).unwrap();
    let mut resumed = json(&run(), 0);
    assert_eq!(resumed["checkpoint_reused"], 2);
    resumed.as_object_mut().unwrap().remove("checkpoint_reused");
    resumed.as_object_mut().unwrap().remove("timings").unwrap();
    assert_eq!(resumed, first);
    assert!(events().iter().any(|row| row["event"] == "phase_resumed"
        && row["phase"] == "source"
        && row["reused"].as_u64().unwrap() == 2));

    write(
        &path,
        "src/lib.rs",
        "pub fn value() -> u32 { 8 }\n#[test] fn exact_value() { assert_eq!(value(), 8); }\n",
    );
    assert_eq!(json(&run(), 0)["mutants_killed"], 2);
    // The log is compacted when it is opened: what this run wrote follows its start.
    let changed = events();
    let before = changed
        .iter()
        .rposition(|row| row["event"] == "campaign_started")
        .unwrap();
    assert!(
        changed[before..]
            .iter()
            .any(|row| row["event"] == "phase_started" && row["phase"] == "source")
    );
    assert!(
        !changed[before..]
            .iter()
            .any(|row| row["event"] == "phase_resumed")
    );
}

#[test]
fn cargo_output_assets_work_in_a_child_with_a_cleared_environment() {
    let path = package("output-fixture-cli");
    write(&path, "assets/message.txt", "isolated asset");
    write(
        &path,
        "src/bin/helper.rs",
        r#"
fn main() {
    let exe = std::env::current_exe().unwrap();
    print!("{}", std::fs::read_to_string(exe.parent().unwrap().join("runtime/message.txt")).unwrap());
}
"#,
    );
    write(
        &path,
        "tests/child.rs",
        r#"
#[test]
fn child_reads_asset() {
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_helper")).env_clear().output().unwrap();
    assert!(child.status.success(), "{:?}", child.stderr);
    assert_eq!(child.stdout, b"isolated asset");
    assert_eq!(campaign_example::value(), 9);
}
"#,
    );
    let mut args = vec![
        "--source-only",
        "--test-target",
        "child",
        "--lines",
        "src/lib.rs:1",
        "--quiet",
        "--json",
    ];
    let missing = command(&path, &args).output_within_limit().unwrap();
    assert_eq!(missing.status.code(), Some(1));
    args.extend(["--copy-output-fixture", "assets=debug/runtime"]);
    let report = json(&command(&path, &args).output_within_limit().unwrap(), 0);
    assert_eq!(report["mutants_killed"], 2);
    assert_eq!(
        report["analysis"]["output_fixtures"][0]["to"],
        "debug/runtime"
    );
}

#[cfg(unix)]
#[test]
fn explicit_fixture_exclusion_only_omits_a_confined_entry() {
    let path = package("dangling-fixture-cli");
    write(&path, "vendor/module.txt", "sdk");
    fs::create_dir_all(path.join("vendor/.bin")).unwrap();
    std::os::unix::fs::symlink("../missing", path.join("vendor/.bin/glob")).unwrap();
    let mut args = vec!["--list", "--quiet", "--json", "--copy-fixture", "vendor"];
    let strict = command(&path, &args).output_within_limit().unwrap();
    assert_eq!(strict.status.code(), Some(1));
    args.extend(["--copy-fixture-exclude", "vendor/.bin/glob"]);
    let report = json(&command(&path, &args).output_within_limit().unwrap(), 0);
    assert_eq!(
        report["analysis"]["copy_fixture_excludes"][0],
        "vendor/.bin/glob"
    );
    assert_eq!(
        fs::read_to_string(path.join("target/tmt/src/vendor/module.txt")).unwrap(),
        "sdk"
    );
    assert!(!path.join("target/tmt/src/vendor/.bin/glob").exists());
    fs::remove_file(path.join("vendor/.bin/glob")).unwrap();
    std::os::unix::fs::symlink("../../../missing", path.join("vendor/.bin/glob")).unwrap();
    let outside = command(&path, &args).output_within_limit().unwrap();
    assert_eq!(outside.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&outside.stderr).contains("outside the workspace"));
}

#[cfg(unix)]
#[test]
fn wrapper_can_clean_up_after_mutant_timeout_or_use_force_only() {
    let path = package("wrapper-grace-cli");
    write(
        &path,
        "src/lib.rs",
        r#"pub fn value() -> bool { true }
#[test]
fn running() {
    if !value() { std::thread::sleep(std::time::Duration::from_secs(10)); }
}
"#,
    );
    wrapper(
        &path,
        r#"#!/bin/sh
set -eu
entry=$(mktemp -d "$FIXTURE_SCRATCH/wrapper.XXXXXX")
trap 'rmdir "$entry"' EXIT
trap 'exit 143' TERM
"$@" &
wait "$!"
"#,
    );
    let scratch = path.join("target/cleanup");
    fs::create_dir_all(&scratch).unwrap();
    for (grace, entries) in [("2", 0), ("0", 1)] {
        let args = [
            "--source-only",
            "--lines",
            "src/lib.rs:1",
            "--test-wrapper",
            "wrap",
            "--wrapper-grace",
            grace,
            "--timeout",
            "1",
            "--quiet",
            "--json",
        ];
        let run = command(&path, &args)
            .env("FIXTURE_SCRATCH", &scratch)
            .output_within_limit()
            .unwrap();
        let report = json(&run, 3);
        assert_eq!(report["mutants_timed_out"], 1);
        assert_eq!(fs::read_dir(&scratch).unwrap().count(), entries);
    }
}

#[cfg(unix)]
#[test]
fn isolated_baselines_use_the_opt_in_worker_count_and_keep_order() {
    let path = package("baseline-jobs-cli");
    write(
        &path,
        "src/lib.rs",
        r#"pub fn value() -> u32 { 9 }
#[test] fn aa() { assert_eq!(value(), 9); }
#[test] fn bb() { assert_eq!(value(), 9); }
"#,
    );
    wrapper(
        &path,
        r#"#!/bin/sh
set -eu
if [ -n "${TMT_TRACE:-}" ]; then
    touch "$FIXTURE_SCRATCH/$TMT_TEST"
    attempts=0
    until [ -f "$FIXTURE_SCRATCH/aa" ] && [ -f "$FIXTURE_SCRATCH/bb" ]; do
        attempts=$((attempts + 1))
        [ "$attempts" -lt 100 ] || exit 91
        sleep 0.02
    done
fi
exec "$@"
"#,
    );
    let scratch = path.join("target/baselines");
    fs::create_dir_all(&scratch).unwrap();
    let args = [
        "--json",
        "--lines",
        "src/lib.rs:1",
        "--test-wrapper",
        "wrap",
        "--baseline-jobs",
        "2",
    ];
    let run = command(&path, &args)
        .env("FIXTURE_SCRATCH", &scratch)
        .output_within_limit()
        .unwrap();
    let report = json(&run, 0);
    let tests = report["analysis"]["test_selection"]["tests"]
        .as_array()
        .unwrap();
    assert!(tests[0].as_str().unwrap().ends_with("::aa"));
    assert!(tests[1].as_str().unwrap().ends_with("::bb"));
    assert!(String::from_utf8_lossy(&run.stderr).contains("baselines: 2/2 completed"));
}

#[test]
fn stage_external_supports_monorepo_parent_relative_paths_and_skips_repair_when_missing() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("monorepo-parent-relative");
    if root.exists() {
        fs::remove_dir_all(&root).unwrap();
    }
    let pkg = root.join("apps/api");
    fs::create_dir_all(pkg.join("src")).unwrap();
    write(&root, "proto/contract.txt", "v1-contract");
    write(&root, "testdata/cases.txt", "42");
    write(
        &pkg,
        "Cargo.toml",
        "[package]\nname = \"api\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[workspace]\n",
    );
    write(
        &pkg,
        "build.rs",
        r#"fn main() {
    let text = std::fs::read_to_string("../../proto/contract.txt").expect("proto missing");
    println!("cargo:rustc-env=CONTRACT_VER={}", text.trim());
}
"#,
    );
    write(
        &pkg,
        "src/lib.rs",
        r#"const CONTRACT: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../proto/contract.txt"));
const CASE: &str = include_str!("../../../testdata/cases.txt");

pub fn is_valid(n: u32) -> bool {
    n >= 4
}

#[test]
fn checks_boundary() {
    assert_eq!(CONTRACT.trim(), "v1-contract");
    assert_eq!(CASE.trim(), "42");
    assert!(!is_valid(3));
    assert!(is_valid(4));
    assert_eq!(env!("CONTRACT_VER"), "v1-contract");
}
"#,
    );

    // Without --stage-external, build.rs fails or include_str! fails without a pointless repair rebuild.
    let missing = command(&pkg, &["--lines", "src/lib.rs:4-6", "--json"])
        .output_within_limit()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    let missing_err = String::from_utf8_lossy(&missing.stderr);
    assert!(
        !missing_err.contains("rebuilding without the sites that failed to compile"),
        "should not trigger repair rebuild: {missing_err}"
    );

    // Also verify missing include_str! alone (when build.rs succeeds) skips repair rebuild.
    let only_include_missing = command(
        &pkg,
        &[
            "--stage-external",
            "../../proto",
            "--lines",
            "src/lib.rs:4-6",
            "--json",
        ],
    )
    .output_within_limit()
    .unwrap();
    assert_eq!(only_include_missing.status.code(), Some(1));
    let include_err = String::from_utf8_lossy(&only_include_missing.stderr);
    assert!(
        include_err.contains("unrelated to instrumentation"),
        "{include_err}"
    );
    assert!(
        !include_err.contains("rebuilding without the sites that failed to compile"),
        "include_str! failure must not trigger repair rebuild: {include_err}"
    );

    // With both external parent paths staged (shorthand + explicit mapping), build and tests succeed.
    let ok = command(
        &pkg,
        &[
            "--stage-external",
            "../../proto",
            "--stage-external",
            &format!("{}=../../testdata", root.join("testdata").display()),
            "--lines",
            "src/lib.rs:4-6",
            "--quiet",
            "--json",
        ],
    )
    .output_within_limit()
    .unwrap();
    let report = json(&ok, 0);
    assert_eq!(
        report["analysis"]["stage_external"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn lib_flag_test_filter_and_selection_hints_work_end_to_end() {
    let path = package("test-filter-and-lib");
    write(
        &path,
        "Cargo.toml",
        "[package]\nname = \"my-api\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[workspace]\n",
    );
    write(
        &path,
        "src/lib.rs",
        r#"pub mod pagination {
    pub fn has_next(page: u32, total: u32) -> bool {
        page < total
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn first_page_has_next() {
            assert!(has_next(1, 2));
        }

        #[test]
        fn last_page_stops() {
            assert!(!has_next(2, 2));
        }
    }
}

#[cfg(test)]
mod unrelated {
    #[test]
    fn other_test() {
        assert_eq!(1 + 1, 2);
    }
}
"#,
    );
    write(&path, "src/main.rs", "fn main() {}\n");
    write(
        &path,
        "tests/smoke.rs",
        "#[test]\nfn smoke_checks() { assert!(my_api::pagination::has_next(1, 2)); assert!(!my_api::pagination::has_next(2, 2)); }\n",
    );

    // 1. --lib + --test-filter selects only pagination module unit tests.
    let filtered = command(
        &path,
        &[
            "--lib",
            "--test-filter",
            "pagination::tests",
            "--lines",
            "src/lib.rs:2-4",
            "--quiet",
            "--json",
        ],
    )
    .output_within_limit()
    .unwrap();
    let report = json(&filtered, 0);
    let selected = report["analysis"]["test_selection"]["tests"]
        .as_array()
        .unwrap();
    assert_eq!(selected.len(), 2, "{selected:?}");
    assert!(
        selected
            .iter()
            .all(|t| t.as_str().unwrap().contains("pagination::tests"))
    );

    // 2. --test smoke runs only the integration test target.
    let integration = command(
        &path,
        &[
            "--test",
            "smoke",
            "--lines",
            "src/lib.rs:2-4",
            "--quiet",
            "--json",
        ],
    )
    .output_within_limit()
    .unwrap();
    let int_report = json(&integration, 0);
    assert_eq!(
        int_report["analysis"]["test_selection"]["tests"],
        serde_json::json!(["my-api::test::smoke::smoke_checks"])
    );

    // 3. --test-target my-api matches the empty bin target and prints a --lib hint.
    let bin_only = command(
        &path,
        &[
            "--test-target",
            "my-api",
            "--lines",
            "src/lib.rs:2-4",
            "--quiet",
        ],
    )
    .output_within_limit()
    .unwrap();
    assert_eq!(bin_only.status.code(), Some(1));
    let bin_err = String::from_utf8_lossy(&bin_only.stderr);
    assert!(
        bin_err.contains("--lib") && bin_err.contains("my_api"),
        "{bin_err}"
    );

    // 4. --include-test with a module prefix fails with a --test-filter hint.
    let prefix = command(
        &path,
        &[
            "--lib",
            "--include-test",
            "pagination::tests",
            "--lines",
            "src/lib.rs:2-4",
            "--quiet",
        ],
    )
    .output_within_limit()
    .unwrap();
    assert_eq!(prefix.status.code(), Some(1));
    let prefix_err = String::from_utf8_lossy(&prefix.stderr);
    assert!(
        prefix_err.contains("--test-filter pagination::tests"),
        "{prefix_err}"
    );
}

#[test]
fn repair_cache_avoids_second_rebuild_on_repeat_run_and_invalidates_on_edit() {
    let path = package("repair-cache-e2e");
    // `longest` takes the larger of two `String`s by value, which the `max` probe (it only
    // borrows the receiver) cannot do: a compile error forces a repair rebuild on the
    // first run.
    write(
        &path,
        "src/lib.rs",
        r#"pub fn longest(a: String, b: String) -> String {
    let suffix = "1";
    a.max(b) + suffix
}

pub fn check(n: u32) -> bool {
    n >= 4
}

#[test]
fn covers_both() {
    assert_eq!(longest("a".into(), "b".into()), "b1");
    assert!(!check(3));
    assert!(check(4));
}
"#,
    );

    let first = command(&path, &["--json"]).output_within_limit().unwrap();
    let first_report = json(&first, 0);
    let first_stderr = String::from_utf8_lossy(&first.stderr);
    assert!(
        first_stderr.contains("rebuilding without the sites that failed to compile"),
        "expected repair rebuild on first run: {first_stderr}"
    );
    assert!(
        path.join("target/tmt/.tmt-repair-cache.json").is_file(),
        "repair cache file should be written after successful build"
    );

    // Second identical run must reuse the cached exclusion and skip the repair rebuild.
    let second = command(&path, &["--json"]).output_within_limit().unwrap();
    let second_report = json(&second, 0);
    let second_stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        second_stderr.contains("reusing") && second_stderr.contains("cached repair exclusion"),
        "expected cached repair reuse message: {second_stderr}"
    );
    assert!(
        !second_stderr.contains("rebuilding without the sites that failed to compile"),
        "repeat run should not trigger a repair rebuild: {second_stderr}"
    );
    assert_eq!(first_report["skipped"], second_report["skipped"]);

    // Editing the source invalidates the cache so repair runs again cleanly.
    write(
        &path,
        "src/lib.rs",
        r#"pub fn longest(a: String, b: String) -> String {
    let suffix = "10";
    a.max(b) + suffix
}

pub fn check(n: u32) -> bool {
    n >= 4
}

#[test]
fn covers_both() {
    assert_eq!(longest("a".into(), "b".into()), "b10");
    assert!(!check(3));
    assert!(check(4));
}
"#,
    );
    let edited = command(&path, &["--json"]).output_within_limit().unwrap();
    let _ = json(&edited, 0);
    let edited_stderr = String::from_utf8_lossy(&edited.stderr);
    assert!(
        !edited_stderr.contains("cached repair exclusion"),
        "source edit must invalidate repair cache: {edited_stderr}"
    );
    assert!(
        edited_stderr.contains("rebuilding without the sites that failed to compile"),
        "source edit should re-run repair: {edited_stderr}"
    );

    // Changing build.rs alone (without touching src/lib.rs) must also invalidate the repair cache.
    write(
        &path,
        "build.rs",
        "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); }\n",
    );
    let build_rs_changed = command(&path, &["--json"]).output_within_limit().unwrap();
    let _ = json(&build_rs_changed, 0);
    let build_rs_stderr = String::from_utf8_lossy(&build_rs_changed.stderr);
    assert!(
        !build_rs_stderr.contains("cached repair exclusion"),
        "build.rs change must invalidate repair cache: {build_rs_stderr}"
    );
}

#[test]
fn workspace_catalogue_has_one_snapshot_and_streamed_reports() {
    let path = package("catalogue-stream");
    write(
        &path,
        "Cargo.toml",
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
    );
    for name in ["a", "b"] {
        write(
            &path,
            &format!("{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n"),
        );
        write(
            &path,
            &format!("{name}/src/lib.rs"),
            "pub fn value() -> u32 { 9 }\n#[test] fn checks() { assert_eq!(value(), 9); }\n",
        );
    }
    let run = command(&path, &["--workspace", "--list", "--jsonl"])
        .output_within_limit()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let lines = String::from_utf8(run.stdout).unwrap();
    let records: Vec<Value> = lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 2);
    for (record, name) in records.iter().zip(["a", "b"]) {
        assert_eq!(record["package"], name);
        assert_eq!(
            record["report"]["mutants"][0]["edits"][0]["file"],
            "src/lib.rs"
        );
    }
    let work = path.join("target/tmt-workspace");
    assert!(work.join(".catalogue/src/a/src/lib.rs").exists());
    assert!(!work.join("a").exists() && !work.join("b").exists());

    write(
        &path,
        "b/src/lib.rs",
        "compile_error!(\"second member failed\");\n",
    );
    let run = command(&path, &["--workspace", "--jsonl", "--quiet"])
        .output_within_limit()
        .unwrap();
    assert_eq!(run.status.code(), Some(1));
    let output = String::from_utf8(run.stdout).unwrap();
    let records: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["report"]["package"], "a");
    assert!(
        records[1]["error"]
            .as_str()
            .unwrap()
            .contains("second member failed")
    );
}

#[test]
fn checkpoint_cannot_reuse_a_different_test_selection_and_completes_an_empty_scope() {
    let path = package("checkpoint-selection");
    write(
        &path,
        "src/lib.rs",
        "pub fn value() -> u32 { 9 }\n#[test] fn detects() { assert_eq!(value(), 9); }\n#[test] fn accepts() { assert!(value() < 10); }\n",
    );
    let args = [
        "--source-only",
        "--checkpoint",
        "--quiet",
        "--json",
        "--include-test",
    ];
    let detected = json(
        &command(
            &path,
            &[&args[..], &["detects", "--lines", "src/lib.rs:1"]].concat(),
        )
        .output_within_limit()
        .unwrap(),
        0,
    );
    let survived = json(
        &command(
            &path,
            &[&args[..], &["accepts", "--lines", "src/lib.rs:1"]].concat(),
        )
        .output_within_limit()
        .unwrap(),
        2,
    );
    assert_eq!(detected["mutants_killed"], 2);
    assert_eq!(survived["mutants_killed"], 0);
    let empty = json(
        &command(
            &path,
            &[&args[..], &["accepts", "--lines", "src/lib.rs:2"]].concat(),
        )
        .output_within_limit()
        .unwrap(),
        0,
    );
    assert_eq!(empty["evaluation"], "no_sites");
    let log = fs::read_to_string(empty["analysis"]["checkpoint"].as_str().unwrap()).unwrap();
    let events: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[events.len() - 2]["event"], "campaign_started");
    assert_eq!(events.last().unwrap()["event"], "campaign_completed");
    assert!(!events.iter().any(|row| row["event"] == "phase_resumed"));
}

#[cfg(unix)]
#[test]
fn failed_serial_baseline_stops_before_the_next_test() {
    let path = package("baseline-failure-cli");
    write(
        &path,
        "src/lib.rs",
        r#"pub fn value() -> u32 { 9 }
#[test] fn first() { assert_eq!(value(), 9); }
#[test] fn second() { assert_eq!(value(), 9); }
"#,
    );
    wrapper(
        &path,
        r#"#!/bin/sh
touch "$FIXTURE_SCRATCH/$TMT_TEST"
exit 91
"#,
    );
    let scratch = path.join("target/fail-fast");
    fs::create_dir_all(&scratch).unwrap();
    let output = command(&path, &["--json", "--test-wrapper", "wrap"])
        .env("FIXTURE_SCRATCH", &scratch)
        .output_within_limit()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(scratch.join("first").exists());
    assert!(!scratch.join("second").exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("::first"));
}

#[cfg(unix)]
#[test]
fn spanless_cargo_linker_error_survives_the_cli_failure() {
    let path = package("linker-diagnostic-cli");
    let tool = path.join("target/tools");
    fs::create_dir_all(&tool).unwrap();
    wrapper(
        &tool,
        r#"#!/bin/sh
if [ "$1" = test ]; then
    printf '%s\n' '{"reason":"compiler-message","message":{"level":"error","message":"linking with cc failed","rendered":"ld: library not found for -liconv","spans":[]}}'
    printf '%s\n' 'error: could not compile campaign-example' >&2
    exit 101
fi
exec "$FIXTURE_CARGO" "$@"
"#,
    );
    fs::rename(tool.join("wrap"), tool.join("cargo")).unwrap();
    let path_var = std::env::join_paths(
        std::iter::once(tool).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let run = command(&path, &["--quiet", "--json"])
        .env("FIXTURE_CARGO", env!("CARGO"))
        .env("PATH", path_var)
        .output_within_limit()
        .unwrap();
    assert_eq!(run.status.code(), Some(1));
    assert!(run.stdout.is_empty());
    let diagnostic = String::from_utf8_lossy(&run.stderr);
    assert!(
        diagnostic.contains("ld: library not found for -liconv"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("could not compile campaign-example"),
        "{diagnostic}"
    );
}

#[cfg(unix)]
#[test]
fn active_test_child_protects_work_copy_after_tmt_parent_exits() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    struct Release(PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = fs::write(&self.0, b"");
        }
    }

    let path = package("interrupted-parent-cli");
    let gate = path.join("target/gate");
    fs::create_dir_all(&gate).unwrap();
    let release = Release(gate.join("release"));
    wrapper(
        &path,
        r#"#!/bin/sh
set -eu
touch "$FIXTURE_SCRATCH/ready"
left=9000
until [ -f "$FIXTURE_SCRATCH/release" ]; do
    left=$((left - 1))
    [ "$left" -gt 0 ] || exit 91
    sleep 0.02
done
exec "$@"
"#,
    );
    let mut child = command(&path, &["--quiet", "--test-wrapper", "wrap"])
        .env("FIXTURE_SCRATCH", &gate)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The fixture is built before its tests start: on a busy machine that takes a while.
    // The waits end as soon as what they wait for is there, so they cost nothing when
    // it is quick.
    let began = Instant::now();
    while !gate.join("ready").exists() && began.elapsed() < Duration::from_secs(150) {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("tmt exited before the test started: {status}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Force-kill the parent CLI (SIGKILL) so it cannot run its cooperative SIGTERM/SIGINT
    // reaping handler, simulating an abrupt parent crash that leaves the test child alive.
    assert!(
        Command::new("kill")
            .args(["-KILL", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert!(!child.wait().unwrap().success());
    assert!(gate.join("ready").exists());
    let list = || {
        command(&path, &["--quiet", "--list"])
            .output_within_limit()
            .unwrap()
    };
    // On Linux the test child is killed with its parent (`PR_SET_PDEATHSIG`): nothing is
    // left to protect the work copy from, and it is free without the child being released.
    #[cfg(not(target_os = "linux"))]
    {
        let blocked = list();
        assert_eq!(
            blocked.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&blocked.stderr)
        );
        assert!(String::from_utf8_lossy(&blocked.stderr).contains("another tmt run"));
        drop(release);
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let result = list();
        if result.status.success() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    #[cfg(target_os = "linux")]
    drop(release);
}

#[test]
fn timeout_recheck_policy_distinguishes_parallel_and_serial_verdicts() {
    let path = package("timeout-recheck-cli");
    write(
        &path,
        "src/lib.rs",
        r#"pub fn value(n: u32) -> bool { n > 0 }
#[test]
fn hangs_on_false() {
    if !value(1) { std::thread::sleep(std::time::Duration::from_secs(10)); }
}
"#,
    );
    let args = [
        "--json",
        "--lines",
        "src/lib.rs:1",
        "--jobs",
        "2",
        "--timeout",
        "1",
        "--timeout-recheck",
    ];
    let none = command(&path, &[&args[..], &["none"]].concat())
        .output_within_limit()
        .unwrap();
    let unconfirmed = json(&none, 3);
    let count = unconfirmed["timeout_rechecks"]["first_pass"]
        .as_u64()
        .unwrap();
    assert!(count > 0, "{unconfirmed:#}");
    assert_eq!(unconfirmed["timeout_rechecks"]["unconfirmed"], count);
    assert_eq!(unconfirmed["mutants_killed"], 0);

    let serial = command(&path, &[&args[..], &["serial"]].concat())
        .output_within_limit()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&serial.stderr).contains("serial timeout rechecks"),
        "{}",
        String::from_utf8_lossy(&serial.stderr)
    );
    let confirmed: Value = serde_json::from_slice(&serial.stdout).unwrap();
    assert_eq!(confirmed["timeout_rechecks"]["confirmed"], count);
    assert_eq!(confirmed["timeout_rechecks"]["unconfirmed"], 0);
    assert_eq!(confirmed["mutants_killed"], count);
}

#[test]
fn checkpoint_accounts_for_effective_build_script_environment() {
    let path = package("checkpoint-build-script");
    write(
        &path,
        "build.rs",
        r#"
fn main() {
    let mode = std::env::var("FIXTURE_MODE_FILE").unwrap();
    println!("cargo:rerun-if-changed={mode}");
    println!("cargo:rustc-env=FIXTURE_MODE={}", std::fs::read_to_string(mode).unwrap());
}
"#,
    );
    write(
        &path,
        "src/lib.rs",
        r#"pub fn value() -> u32 { 9 }
#[test] fn verifies() {
    if env!("FIXTURE_MODE") == "strict" { assert_eq!(value(), 9); }
    else { assert!(value() < 10); }
}
"#,
    );
    write(&path, "target/mode", "strict");
    let args = [
        "--source-only",
        "--checkpoint",
        "--lines",
        "src/lib.rs:1",
        "--quiet",
        "--json",
    ];
    let run = || {
        command(&path, &args)
            .env("FIXTURE_MODE_FILE", path.join("target/mode"))
            .output_within_limit()
            .unwrap()
    };
    assert_eq!(json(&run(), 0)["mutants_killed"], 2);
    write(&path, "target/mode", "loose");
    assert_eq!(json(&run(), 2)["mutants_killed"], 0);
}

#[test]
fn explicit_timeout_warns_once_for_the_selected_slow_test() {
    let path = package("explicit-timeout-slow-baseline");
    write(
        &path,
        "src/lib.rs",
        r#"pub fn is_positive(value: i32) -> bool { value > 0 }
#[test]
fn slow_test() {
    std::thread::sleep(std::time::Duration::from_millis(1_300));
    assert!(is_positive(1));
    assert!(!is_positive(0));
}
#[test]
fn fast_test() {
    assert!(is_positive(1));
    assert!(!is_positive(0));
}
"#,
    );
    let args = [
        "--json",
        "--jobs",
        "8",
        "--no-effects",
        "--timeout-recheck",
        "none",
        "--include-test",
        "slow_test",
        "--timeout",
        "1",
    ];
    let run = command(&path, &args).output_within_limit().unwrap();
    let report = json(&run, 3);
    assert_eq!(report["analysis"]["timeout_seconds"], 1);
    assert!(report["timeout_rechecks"]["unconfirmed"].as_u64().unwrap() > 1);
    let stderr = String::from_utf8_lossy(&run.stderr);
    let mut warnings = stderr.lines().filter(|line| line.contains("warning:"));
    let warning = warnings
        .next()
        .unwrap_or_else(|| panic!("missing warning:\n{stderr}"));
    assert!(
        warning.contains("slow_test") && warning.contains("--timeout 1"),
        "{warning}"
    );
    assert!(
        warning.contains("took ") || warning.contains("still running after "),
        "{warning}"
    );
    assert!(warnings.next().is_none(), "{stderr}");
    assert!(stderr.find(warning).unwrap() < stderr.find("waiting for mutant tests").unwrap());

    let run = command(
        &path,
        &[
            "--json",
            "--quiet",
            "--no-effects",
            "--include-test",
            "fast_test",
            // Far above what the fast test takes, so that a loaded machine starting the
            // test binary slowly does not turn it into a timeout.
            "--timeout",
            "5",
        ],
    )
    .output_within_limit()
    .unwrap();
    let report = json(&run, 0);
    assert_eq!(report["mutants_timed_out"], 0);
    assert!(!String::from_utf8_lossy(&run.stderr).contains("warning:"));
}

#[test]
fn timeout_warning_does_not_use_the_whole_binary_for_an_automatic_filter() {
    let path = package("explicit-timeout-filtered-baseline");
    write(
        &path,
        "src/lib.rs",
        r#"pub fn is_positive(value: i32) -> bool { value > 0 }
#[test]
fn slow_unrelated_test() {
    std::thread::sleep(std::time::Duration::from_millis(1_300));
}
#[test]
fn relevant_test() {
    assert!(is_positive(1));
    assert!(!is_positive(0));
}
"#,
    );
    let run = command(
        &path,
        &[
            "--json",
            "--quiet",
            "--lines",
            "src/lib.rs:1",
            "--no-effects",
            "--timeout",
            "1",
        ],
    )
    .output_within_limit()
    .unwrap();
    let report = json(&run, 0);
    assert!(report["mutants_run"].as_u64().unwrap() > 0);
    assert!(!String::from_utf8_lossy(&run.stderr).contains("warning:"));
}

#[test]
fn source_only_timeout_warning_remains_visible_in_quiet_json_mode() {
    let path = package("explicit-timeout-source-baseline");
    write(
        &path,
        "src/lib.rs",
        r#"pub fn value() -> bool { true }
#[test]
fn slow_test() {
    std::thread::sleep(std::time::Duration::from_millis(1_300));
    assert!(value());
}
"#,
    );
    let run = command(
        &path,
        &[
            "--json",
            "--quiet",
            "--source-only",
            "--lines",
            "src/lib.rs:1",
            "--include-test",
            "slow_test",
            "--timeout",
            "1",
        ],
    )
    .output_within_limit()
    .unwrap();
    let report = json(&run, 3);
    assert_eq!(report["mutants_timed_out"], 1);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(
        stderr.contains("warning:")
            && stderr.contains("slow_test")
            && stderr.contains("--timeout 1"),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn tracing_overhead_alone_does_not_trigger_the_timeout_warning() {
    let path = package("explicit-timeout-trace-overhead");
    wrapper(
        &path,
        r#"#!/bin/sh
if [ -n "${TMT_TRACE:-}" ]; then
    sleep 1.3
fi
exec "$@"
"#,
    );
    let run = command(
        &path,
        &[
            "--json",
            "--quiet",
            "--no-effects",
            "--test-wrapper",
            "wrap",
            "--timeout",
            "1",
        ],
    )
    .output_within_limit()
    .unwrap();
    let report = json(&run, 0);
    assert!(report["mutants_run"].as_u64().unwrap() > 0);
    assert!(!String::from_utf8_lossy(&run.stderr).contains("warning:"));
}

#[test]
fn timeout_warning_uses_the_baseline_when_the_filter_names_every_test() {
    let path = package("explicit-timeout-all-test-names");
    write(
        &path,
        "src/lib.rs",
        r#"pub fn is_positive(value: i32) -> bool { value > 0 }
#[test]
fn slow_test() {
    std::thread::sleep(std::time::Duration::from_millis(1_300));
    assert!(is_positive(1));
    assert!(!is_positive(0));
}
"#,
    );
    let run = command(
        &path,
        &[
            "--quiet",
            "--json",
            "--no-effects",
            "--jobs",
            "8",
            "--timeout-recheck",
            "none",
            "--lines",
            "src/lib.rs:1",
            "--timeout",
            "1",
        ],
    )
    .output_within_limit()
    .unwrap();
    let report = json(&run, 3);
    assert!(report["timeout_rechecks"]["unconfirmed"].as_u64().unwrap() > 1);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(
        stderr.contains("warning:")
            && stderr.contains("campaign_example")
            && stderr.contains("--timeout 1"),
        "{stderr}"
    );
}

#[test]
fn disjoint_bitops_capacity_hints_and_constant_logic_swap_do_not_emit_false_gaps() {
    let path = package("router-native-noise-fixes");
    write(
        &path,
        "src/lib.rs",
        r#"pub fn pack_nibbles(hi: u8, lo: u8) -> u8 {
    (hi << 4) | (lo >> 4)
}

pub fn build_buf(n: usize) -> String {
    let mut v: Vec<u8> = Vec::with_capacity(n * 3);
    v.reserve_exact(n * 2);
    Vec::reserve(&mut v, n + 4);
    let mut s = String::with_capacity(n + 8);
    for _ in 0..n {
        v.push(b'x');
        s.push('x');
    }
    let _ = v.len();
    s
}

pub fn matches_tag(s: &str) -> bool {
    s == "$undefined" || s == "$u"
}

pub fn in_range(x: i32) -> bool {
    x > 0 && x < 10
}

pub fn side_effect_and(ok: bool, count: &mut usize) -> bool {
    ok && {
        *count += 1;
        true
    }
}

#[test]
fn covers_all() {
    assert_eq!(pack_nibbles(0x0a, 0xb0), 0xab);
    assert_eq!(pack_nibbles(0x05, 0x30), 0x53);
    assert_eq!(build_buf(2), "xx");
    assert!(!matches_tag("hello"));
    assert!(in_range(5));
    let mut c = 0;
    assert!(side_effect_and(true, &mut c));
}
"#,
    );
    let run = command(&path, &["--quiet", "--json", "--no-effects"])
        .output_within_limit()
        .unwrap();
    let report = json(&run, 2);
    let findings = report["findings"].as_array().unwrap();

    // 1. Disjoint `(hi << 4) | (lo >> 4)` on u8 must not report `|` -> `^` as an INPUT GAP.
    let bitop_gaps: Vec<&Value> = findings
        .iter()
        .filter(|f| f["code"].as_str() == Some("(hi << 4) | (lo >> 4)"))
        .collect();
    assert!(
        bitop_gaps.is_empty(),
        "unexpected bitop gaps: {bitop_gaps:#?}"
    );

    // 2. Standard capacity-hint arguments and reserve statements must not report gaps.
    let cap_gaps: Vec<&Value> = findings
        .iter()
        .filter(|f| {
            matches!(
                f["code"].as_str(),
                Some(
                    "n * 3"
                        | "n * 2"
                        | "n + 4"
                        | "n + 8"
                        | "v.reserve_exact(n * 2);"
                        | "Vec::reserve(&mut v, n + 4);"
                )
            )
        })
        .collect();
    assert!(
        cap_gaps.is_empty(),
        "unexpected capacity gaps: {cap_gaps:#?}"
    );

    // 3. Pure constant-operand `||` and `&&` must not emit enclosing `ASSERTION GAP` for `||` <-> `&&`.
    let logic_assertion_gaps: Vec<&Value> = findings
        .iter()
        .filter(|f| {
            f["kind"].as_str() == Some("assertion_gap")
                && matches!(
                    f["code"].as_str(),
                    Some("s == \"$undefined\" || s == \"$u\"" | "x > 0 && x < 10")
                )
        })
        .collect();
    assert!(
        logic_assertion_gaps.is_empty(),
        "unexpected enclosing logic assertion gaps: {logic_assertion_gaps:#?}"
    );

    // 4. Side-effecting RHS in `&&` must still emit an ASSERTION GAP when swap survives.
    assert!(
        findings.iter().any(|f| {
            f["kind"].as_str() == Some("assertion_gap")
                && f["item"].as_str() == Some("side_effect_and")
                && f["survivors"]
                    .as_array()
                    .is_some_and(|s| s.iter().any(|v| v.as_str().unwrap_or("").contains("||")))
        }),
        "expected side-effecting logic swap assertion gap in {findings:#?}"
    );

    // 5. Inner constant INPUT GAPs are still reported, and survivor counts reconcile.
    assert!(
        findings
            .iter()
            .any(|f| f["kind"] == "input_gap" && f["code"].as_str() == Some("s == \"$undefined\"")),
        "expected inner input gap in {findings:#?}"
    );
    assert!(
        report["survivor_breakdown"]["redundant_constant"]
            .as_u64()
            .unwrap()
            >= 2,
        "expected redundant_constant to account for constant logic swaps: {report:#}"
    );
    let run_count = report["mutants_run"].as_u64().unwrap();
    let killed = report["mutants_killed"].as_u64().unwrap();
    let survived = report["mutants_survived"].as_u64().unwrap();
    assert_eq!(run_count, killed + survived);
    let b = &report["survivor_breakdown"];
    let sum = b["reported"].as_u64().unwrap()
        + b["suppressed"].as_u64().unwrap()
        + b["redundant_constant"].as_u64().unwrap()
        + b["preexisting_unchanged"].as_u64().unwrap()
        + b["unchanged_not_compared"].as_u64().unwrap()
        + b["unconfirmed_gap"].as_u64().unwrap();
    assert_eq!(survived, sum);
}

#[test]
fn widening_cast_bitpack_and_byte_char_nearest_values_e2e() {
    let path = package("bitpack-literal-ux");
    write(
        &path,
        "src/lib.rs",
        r#"
pub fn pack_u8(first: u8, second: u8, third: u8) -> u32 {
    ((first as u32) << 16) | ((second as u32) << 8) | third as u32
}

pub fn pack_i8(first: i8, second: i8) -> u32 {
    ((first as u32) << 8) | (second as u32)
}

pub fn is_tag_a(tag: u8) -> bool {
    tag == b'A'
}

pub fn is_char_a(ch: char) -> bool {
    ch == 'A'
}

pub fn above_surrogate(ch: char) -> bool {
    ch >= '\u{e000}'
}

#[test]
fn covers_cases() {
    assert_eq!(pack_u8(0x12, 0x34, 0x56), 0x0012_3456);
    assert_eq!(pack_i8(0x12, 0x34), 0x0000_1234);
    assert!(!is_tag_a(b'o'));
    assert!(!is_char_a('o'));
    assert!(!above_surrogate('\u{d7ff}'));
    assert!(above_surrogate('\u{e000}'));
}
"#,
    );
    let run = command(&path, &["--quiet", "--json", "--no-effects"])
        .output_within_limit()
        .unwrap();
    let report = json(&run, 2);
    let findings = report["findings"].as_array().unwrap();

    // 1. Widening u8 bit-packing must not report `|` -> `^` INPUT GAPs.
    let pack_u8_gaps: Vec<&Value> = findings
        .iter()
        .filter(|f| f["item"].as_str() == Some("pack_u8"))
        .collect();
    assert!(
        pack_u8_gaps.is_empty(),
        "unexpected pack_u8 gaps: {pack_u8_gaps:#?}"
    );

    // 2. Signed i8 widening must still report `|` -> `^` INPUT GAP (sign-extension can overlap).
    assert!(
        findings.iter().any(|f| {
            f["item"].as_str() == Some("pack_i8")
                && f["kind"].as_str() == Some("input_gap")
                && f["survivors"]
                    .as_array()
                    .is_some_and(|s| s.iter().any(|v| v.as_str().unwrap_or("").contains('^')))
        }),
        "expected signed widening pack_i8 | -> ^ input gap in {findings:#?}"
    );

    // 3. Byte and char literal comparisons show readable literal + numeric value in observed.
    let tag_gap = findings
        .iter()
        .find(|f| f["item"].as_str() == Some("is_tag_a") && f["kind"] == "input_gap")
        .expect("expected input_gap for is_tag_a");
    assert_eq!(
        tag_gap["observed"].as_str(),
        Some("nearest values the tests passed: `tag` = b'o' (111)")
    );

    let char_gap = findings
        .iter()
        .find(|f| f["item"].as_str() == Some("is_char_a") && f["kind"] == "input_gap")
        .expect("expected input_gap for is_char_a");
    assert_eq!(
        char_gap["observed"].as_str(),
        Some("nearest values the tests passed: `ch` = 'o' (111)")
    );

    // 4. Surrogate boundary (`\u{d7ff}` and `\u{e000}`) is contiguous in scalar space:
    // no spurious input_gap or surrogate code point suggestion is emitted.
    let surrogate_gaps: Vec<&Value> = findings
        .iter()
        .filter(|f| f["item"].as_str() == Some("above_surrogate"))
        .collect();
    assert!(
        surrogate_gaps.is_empty(),
        "unexpected surrogate boundary gaps: {surrogate_gaps:#?}"
    );
}

#[test]
fn runtime_cast_type_probe_handles_inferred_base64_chunks_and_polymorphic_from_e2e() {
    let path = package("runtime-cast-probe");
    write(
        &path,
        "src/lib.rs",
        r#"
type Ptr = *mut u8;

pub fn encode_base64_bytes(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        let block = ((first as u32) << 16) | ((second as u32) << 8) | third as u32;
        output.push(ALPHABET[((block >> 18) & 0x3f) as usize] as char);
        output.push(ALPHABET[((block >> 12) & 0x3f) as usize] as char);
        output.push(if chunk.len() > 1 {
            ALPHABET[((block >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            ALPHABET[(block & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    output
}

pub fn ptr_cast_reborrow(p: &mut u8) -> usize {
    let a = ((p as *mut u8) as usize) | 1;
    let b = ((p as Ptr) as usize) | 1;
    *p = 0;
    a.wrapping_add(b)
}

pub fn generic_from_fallback<T: Copy>(hi: u8, lo: T) -> u32
where
    u32: From<T>,
{
    ((hi as u32) << 8) | u32::from(lo)
}

#[test]
fn exercises_encoders() {
    assert_eq!(encode_base64_bytes(b"Man"), "TWFu");
    assert_eq!(encode_base64_bytes(b"Ma"), "TWE=");
    assert_eq!(encode_base64_bytes(b"M"), "TQ==");
    let mut x = 1u8;
    assert_ne!(ptr_cast_reborrow(&mut x), 0);
    assert_eq!(x, 0);
    // Generic `T` falls back to `CastAny` (None), keeping `|` -> `^` conservative.
    assert_eq!(generic_from_fallback(0x01, 0x02u8), 0x0102);
    assert_eq!(generic_from_fallback(0x01, 0x0002u16), 0x0102);
}
"#,
    );
    let run = command(&path, &["--quiet", "--json", "--no-effects"])
        .output_within_limit()
        .unwrap();
    let report = json(&run, 2);
    let findings = report["findings"].as_array().unwrap();

    // 1. `encode_base64_bytes` with inferred `chunks(3)` / `get().copied().unwrap_or(0)`
    // must not emit `|` -> `^` INPUT GAPs.
    let base64_xor_gaps: Vec<&Value> = findings
        .iter()
        .filter(|f| {
            f["item"].as_str() == Some("encode_base64_bytes")
                && f["survivors"]
                    .as_array()
                    .is_some_and(|s| s.iter().any(|v| v.as_str().unwrap_or("").contains('^')))
        })
        .collect();
    assert!(
        base64_xor_gaps.is_empty(),
        "unexpected base64 | -> ^ gaps: {base64_xor_gaps:#?}"
    );

    // 2. Both `as *mut u8` and `as Ptr` (pointer alias) reborrows compile with 0 skipped sites,
    // and generic `u32::from(lo)` stays conservative and reports `|` -> `^`.
    assert_eq!(
        report["skipped_sites"].as_u64(),
        Some(0),
        "expected no skipped sites (including ptr_cast_reborrow): {report:#}"
    );
    assert!(
        findings.iter().any(|f| {
            f["item"].as_str() == Some("generic_from_fallback")
                && f["kind"].as_str() == Some("input_gap")
                && f["survivors"]
                    .as_array()
                    .is_some_and(|s| s.iter().any(|v| v.as_str().unwrap_or("").contains('^')))
        }),
        "expected generic_from_fallback | -> ^ input gap in {findings:#?}"
    );
}

#[test]
fn targeted_value_mutations_detect_input_gaps_and_respect_custom_types_e2e() {
    let path = package("targeted-value-mutations");
    write(
        &path,
        "src/lib.rs",
        r#"
use std::io::Read;

// 1. Saturating / wrapping arithmetic
pub fn sat_gap(a: u8, b: u8) -> u8 {
    a.saturating_sub(b)
}

pub fn sat_killed(a: u8, b: u8) -> u8 {
    a.saturating_add(b)
}

// 2. String trim (including local variable borrow lifetime)
pub fn trim_gap(s: &str) -> &str {
    let trimmed = s.trim_start();
    trimmed
}

pub fn trim_both_gap(s: String) -> usize {
    s.trim().len()
}

// 3. ASCII case-insensitive equality (str, [u8], u8)
pub fn case_eq_gap(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

pub fn case_eq_killed(a: &[u8], b: &[u8]) -> bool {
    a.eq_ignore_ascii_case(b)
}

pub fn case_eq_byte_gap(a: u8, b: u8) -> bool {
    a.eq_ignore_ascii_case(&b)
}

// 4. Absolute value (signed int & float)
pub fn abs_int_gap(x: i32) -> i32 {
    x.abs()
}

pub fn abs_float_killed(x: f64) -> f64 {
    x.abs()
}

// 5. Iterator take / skip
pub fn skip_zero_gap(xs: &[u32], n: usize) -> Vec<u32> {
    xs.iter().copied().skip(n).collect()
}

pub fn take_survives(xs: &[u32]) -> Vec<u32> {
    xs.iter().copied().take(5).collect()
}

pub fn take_killed(xs: &[u32]) -> Vec<u32> {
    xs.iter().copied().take(2).collect()
}

// std::io::Read::take takes u64, not Iterator::take(usize): must stay opaque without error.
pub fn io_read_take(data: &[u8]) -> usize {
    let mut buf = Vec::new();
    data.take(2).read_to_end(&mut buf).unwrap()
}

// 6. Endian conversion (multi-byte vs 1-byte u8)
pub fn endian_gap(x: u16) -> [u8; 2] {
    x.to_be_bytes()
}

pub fn endian_killed(x: u32) -> u32 {
    x.to_be()
}

pub fn endian_u8_opaque(x: u8) -> [u8; 1] {
    x.to_be_bytes()
}

// 7. Bit counts
pub fn bitcount_gap(x: u32) -> u32 {
    x.leading_zeros()
}

pub fn bitcount_killed(x: u16) -> u32 {
    x.trailing_ones()
}

// 8. Loop control (break <-> continue), plus labeled/value break exclusions
pub fn loop_break_survives(xs: &[u32]) -> u32 {
    let mut out = 0;
    for &x in xs {
        if x == 99 {
            break;
        }
        out += x;
    }
    out
}

pub fn loop_labeled_and_value_break(xs: &[u32]) -> u32 {
    let mut res = 0;
    'blk: {
        if xs.is_empty() {
            break 'blk;
        }
        let mut idx = 0;
        res = loop {
            if idx < xs.len() && xs[idx] == 0 {
                idx += 1;
                continue;
            }
            break xs[idx];
        };
    }
    res
}

pub fn abs_neg_zero_bits(x: f64) -> u64 {
    x.abs().to_bits()
}

pub fn byte_array_case_eq() -> bool {
    b"Ab".eq_ignore_ascii_case(b"aB")
}

pub fn endian_mut_and_double_ref(x: &mut u32) -> u32 {
    let r: &&u32 = &&*x;
    x.to_be().wrapping_add(r.leading_zeros())
}

// Custom type implementing same method names: must stay opaque with 0 false findings.
pub struct Custom(pub i32);

impl Custom {
    pub fn saturating_add(&self, other: i32) -> i32 { self.0 + other }
    pub fn trim(&self) -> i32 { self.0 }
    pub fn eq_ignore_ascii_case(&self, other: i32) -> bool { self.0 == other }
    pub fn abs(&self) -> i32 { self.0 }
    pub fn to_be_bytes(&self) -> i32 { self.0 }
    pub fn leading_zeros(&self) -> i32 { self.0 }
}

pub fn custom_methods(c: &Custom) -> i32 {
    let _ = c.eq_ignore_ascii_case(1);
    c.saturating_add(1) + c.trim() + c.abs() + c.to_be_bytes() + c.leading_zeros()
}

#[test]
fn exercises_all_rules() {
    assert_eq!(sat_gap(10, 3), 7);
    assert_eq!(sat_killed(250, 20), 255);

    assert_eq!(trim_gap("  hi"), "hi");
    assert_eq!(trim_both_gap("  hi".to_string()), 2);

    assert!(case_eq_gap("abc", "abc"));
    assert!(!case_eq_gap("abc", "xyz"));
    assert!(case_eq_killed(b"AbC", b"aBc"));
    assert!(case_eq_byte_gap(b'a', b'a'));

    assert_eq!(abs_int_gap(5), 5);
    assert_eq!(abs_float_killed(-2.5), 2.5);

    assert_eq!(skip_zero_gap(&[1, 2, 3], 0), vec![1, 2, 3]);
    assert_eq!(take_survives(&[1, 2]), vec![1, 2]);
    assert_eq!(take_killed(&[1, 2, 3]), vec![1, 2]);
    assert_eq!(io_read_take(b"abcd"), 2);

    assert_eq!(endian_gap(0x0101), [0x01, 0x01]);
    assert_eq!(endian_killed(0x0102_0304), 0x0102_0304u32.to_be());
    assert_eq!(endian_u8_opaque(0x42), [0x42]);

    assert_eq!(bitcount_gap(0), 32);
    assert_eq!(bitcount_killed(0x0003), 2);

    // 99 is at the very last element, so `break` -> `continue` produces the same sum!
    assert_eq!(loop_break_survives(&[1, 2, 99]), 3);
    assert_eq!(loop_labeled_and_value_break(&[0, 7]), 7);
    assert_eq!(loop_labeled_and_value_break(&[]), 0);

    assert_eq!(abs_neg_zero_bits(-0.0), 0.0f64.to_bits());
    assert!(byte_array_case_eq());
    let mut m = 0x0102_0304u32;
    assert_eq!(endian_mut_and_double_ref(&mut m), m.to_be().wrapping_add(m.leading_zeros()));

    assert_eq!(custom_methods(&Custom(1)), 6);
}
"#,
    );
    let run = command(&path, &["--quiet", "--json", "--no-effects"])
        .output_within_limit()
        .unwrap();
    let report = json(&run, 2);
    assert_eq!(
        report["skipped_sites"].as_u64(),
        Some(0),
        "expected 0 skipped sites: {report:#}"
    );
    let findings = report["findings"].as_array().unwrap();
    let has = |item: &str, kind: &str, needle: &str| {
        findings.iter().any(|f| {
            f["item"].as_str() == Some(item)
                && f["kind"].as_str() == Some(kind)
                && f["survivors"]
                    .as_array()
                    .is_some_and(|s| s.iter().any(|v| v.as_str().unwrap_or("").contains(needle)))
        })
    };

    // Provable INPUT GAPs
    assert!(has("sat_gap", "input_gap", "wrapping_sub"), "{findings:#?}");
    assert!(
        !has("sat_killed", "input_gap", "wrapping_add"),
        "{findings:#?}"
    );
    assert!(
        !has("sat_killed", "assertion_gap", "wrapping_add"),
        "{findings:#?}"
    );

    assert!(has("trim_gap", "input_gap", "trim()"), "{findings:#?}");
    assert!(
        has("trim_both_gap", "input_gap", "trim_start()"),
        "{findings:#?}"
    );
    assert!(
        !has("trim_both_gap", "input_gap", "trim_end()"),
        "{findings:#?}"
    );

    assert!(has("case_eq_gap", "input_gap", "=="), "{findings:#?}");
    assert!(has("case_eq_byte_gap", "input_gap", "=="), "{findings:#?}");
    assert!(!has("case_eq_killed", "input_gap", "=="), "{findings:#?}");
    assert!(
        !has("case_eq_killed", "assertion_gap", "=="),
        "{findings:#?}"
    );

    assert!(
        has("abs_int_gap", "input_gap", "without `.abs()`"),
        "{findings:#?}"
    );
    assert!(
        !has("abs_float_killed", "input_gap", "without `.abs()`"),
        "{findings:#?}"
    );
    assert!(
        !has("abs_float_killed", "assertion_gap", "without `.abs()`"),
        "{findings:#?}"
    );

    assert!(
        has("skip_zero_gap", "input_gap", "skip(0)"),
        "{findings:#?}"
    );
    assert!(
        has("take_survives", "assertion_gap", "take(usize::MAX)"),
        "{findings:#?}"
    );
    assert!(
        !has("take_killed", "assertion_gap", "take(usize::MAX)"),
        "{findings:#?}"
    );
    assert!(
        !has("io_read_take", "input_gap", "take(usize::MAX)"),
        "{findings:#?}"
    );
    assert!(
        !has("io_read_take", "assertion_gap", "take(usize::MAX)"),
        "{findings:#?}"
    );

    assert!(
        has("endian_gap", "input_gap", "to_le_bytes()"),
        "{findings:#?}"
    );
    assert!(
        !has("endian_killed", "input_gap", "to_le()"),
        "{findings:#?}"
    );
    assert!(
        !has("endian_killed", "assertion_gap", "to_le()"),
        "{findings:#?}"
    );
    assert!(
        !has("endian_u8_opaque", "input_gap", "to_le_bytes()"),
        "{findings:#?}"
    );

    assert!(
        has("bitcount_gap", "input_gap", "trailing_zeros()"),
        "{findings:#?}"
    );
    assert!(
        !has("bitcount_killed", "input_gap", "leading_ones()"),
        "{findings:#?}"
    );
    assert!(
        !has("bitcount_killed", "assertion_gap", "leading_ones()"),
        "{findings:#?}"
    );

    assert!(
        !has("abs_neg_zero_bits", "input_gap", "without `.abs()`"),
        "{findings:#?}"
    );
    assert!(
        !has("abs_neg_zero_bits", "assertion_gap", "without `.abs()`"),
        "{findings:#?}"
    );
    assert!(
        !has("byte_array_case_eq", "input_gap", "=="),
        "{findings:#?}"
    );
    assert!(
        !has("endian_mut_and_double_ref", "input_gap", "to_le()"),
        "{findings:#?}"
    );
    assert!(
        !has("endian_mut_and_double_ref", "input_gap", "trailing_zeros()"),
        "{findings:#?}"
    );

    assert!(
        has("loop_break_survives", "assertion_gap", "continue"),
        "{findings:#?}"
    );

    // Custom methods with identical names must not produce any findings for those methods.
    for needle in [
        "wrapping_add",
        "trim_start",
        "trim_end",
        "==",
        "without `.abs()`",
        "to_le_bytes",
        "trailing_zeros",
    ] {
        assert!(
            !has("custom_methods", "input_gap", needle)
                && !has("custom_methods", "assertion_gap", needle),
            "unexpected custom_methods finding for {needle}: {findings:#?}"
        );
    }
}

/// Cargo decides by modification times whether to compile, and ends with success either
/// way. Here a source that the tool writes never becomes newer than the last build (as
/// on a filesystem that keeps whole seconds, or after the clock was set back): every
/// mutant's build is answered with the binary of the original, whose tests pass.
#[cfg(unix)]
#[test]
fn a_mutant_is_never_judged_by_a_binary_that_cargo_did_not_rebuild() {
    use std::os::unix::fs::PermissionsExt;

    let path = package("stale-binary");
    write(
        &path,
        "src/lib.rs",
        "pub fn value() -> u32 { 9 }\npub fn positive(x: i32) -> bool { x > 0 }\n\
         #[test] fn exact_value() { assert_eq!(value(), 9); }\n\
         #[test] fn sign() { assert!(positive(1)); assert!(!positive(0)); assert!(!positive(-1)); }\n",
    );
    let shim = path.join("shim");
    write(
        &shim,
        "cargo",
        "#!/bin/sh\n\
         if [ \"$1\" = test ]; then\n\
           find . -name '*.rs' -exec touch -t 200001010000 {} +\n\
         fi\n\
         exec \"$TMT_TEST_REAL_CARGO\" \"$@\"\n",
    );
    fs::set_permissions(shim.join("cargo"), fs::Permissions::from_mode(0o755)).unwrap();
    let search = std::env::join_paths(
        std::iter::once(shim.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let work = path.join("work");
    let run = command(
        &path,
        &[
            "--source-only",
            "--json",
            "--work-dir",
            work.to_str().unwrap(),
        ],
    )
    .env("PATH", search)
    .env("TMT_TEST_REAL_CARGO", env!("CARGO"))
    .output_within_limit()
    .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    // The tests of this package kill every mutant: a survivor can only come from tests
    // that ran the binary of the original.
    assert_eq!(
        report["findings"].as_array().map(Vec::len),
        Some(0),
        "{report:#}\n{stderr}"
    );
    assert_eq!(report["mutants_killed"], 0, "{report:#}\n{stderr}");
    assert!(
        report["mutants_not_evaluated"].as_u64().unwrap() > 0,
        "{report:#}\n{stderr}"
    );
    assert!(
        stderr.contains("cargo reused an earlier compilation"),
        "{stderr}"
    );
    assert_eq!(run.status.code(), Some(3), "{stderr}");
}

/// A `cargo` on `PATH` that runs the real one after `prepare` (a shell command run in
/// the working copy before every `cargo test`): `PATH` for the run and the directory.
#[cfg(unix)]
fn cargo_shim(path: &Path, prepare: &str) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;

    let shim = path.join("shim");
    write(
        &shim,
        "cargo",
        &format!(
            "#!/bin/sh\n\
             if [ \"$1\" = test ]; then\n\
               {prepare}\n\
             fi\n\
             exec \"$TMT_TEST_REAL_CARGO\" \"$@\"\n"
        ),
    );
    fs::set_permissions(shim.join("cargo"), fs::Permissions::from_mode(0o755)).unwrap();
    std::env::join_paths(
        std::iter::once(shim).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap()
}

#[cfg(unix)]
fn git_in(path: &Path, args: &[&str]) {
    let run = common::git_command(path)
        .args(args)
        .output_within_limit()
        .unwrap();
    assert!(
        run.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&run.stderr)
    );
}

/// `--since` undoes each change and builds it: that build is judged by the binary cargo
/// produced, as a mutant's is. Here no source the tool writes ever becomes newer than the
/// last build, so cargo answers the change undone with the binary of the change, whose
/// tests pass: an `UNTESTED CHANGE` that the tests in fact catch.
#[cfg(unix)]
#[test]
fn a_change_undone_is_never_judged_by_a_binary_that_cargo_did_not_rebuild() {
    let path = package("stale-revert");
    write(&path, ".gitignore", "target/\nCargo.lock\nwork/\nshim/\n");
    write(
        &path,
        "src/lib.rs",
        "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n",
    );
    git_in(&path, &["init", "-q"]);
    git_in(&path, &["add", "-A"]);
    git_in(&path, &["commit", "-q", "-m", "base"]);
    // The change, and tests that tell it from what was there.
    write(
        &path,
        "src/lib.rs",
        "pub fn limit(n: u32) -> bool {\n    n > 4\n}\n\
         #[test] fn edge() { assert!(limit(5)); assert!(!limit(4)); }\n",
    );
    let search = cargo_shim(
        &path,
        "find . -name '*.rs' -exec touch -t 200001010000 {} +",
    );
    let work = path.join("work");
    let run = command(
        &path,
        &[
            "--source-only",
            "--since",
            "HEAD",
            "--json",
            "--work-dir",
            work.to_str().unwrap(),
        ],
    )
    .env("PATH", search)
    .env("TMT_TEST_REAL_CARGO", env!("CARGO"))
    .output_within_limit()
    .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    let untested: Vec<&Value> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| !finding["change_since"].is_null())
        .collect();
    assert!(untested.is_empty(), "{report:#}\n{stderr}");
    assert_eq!(report["mutants_killed"], 0, "{report:#}\n{stderr}");
    assert!(
        report["mutants_not_evaluated"].as_u64().unwrap() > 0,
        "{report:#}\n{stderr}"
    );
    assert!(
        stderr.contains("the change undone is not evaluated: cargo reused an earlier compilation"),
        "{stderr}"
    );
    // A change that was not evaluated keeps the run from passing, as a mutant would.
    assert_eq!(run.status.code(), Some(3), "{report:#}\n{stderr}");
    assert_eq!(report["gate"]["exit_code"], 3, "{report:#}\n{stderr}");
    assert_eq!(
        report["gate"]["reason"], "incomplete_evaluation",
        "{report:#}\n{stderr}"
    );
}

/// With `--also-test`, the tests of another package can compile the mutated file
/// (through `#[path]`). Each of its units is a unit of the file: if cargo reuses it, the
/// tests of that package ran the original, whatever the tested package's units did.
#[cfg(unix)]
#[test]
fn a_mutant_is_never_judged_by_another_package_whose_unit_cargo_reused() {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("stale-other-package");
    if path.exists() {
        fs::remove_dir_all(&path).unwrap();
    }
    write(
        &path,
        "Cargo.toml",
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
    );
    for name in ["a", "b"] {
        write(
            &path,
            &format!("{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n"),
        );
    }
    write(
        &path,
        "a/src/rule.rs",
        "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n",
    );
    write(&path, "a/src/lib.rs", "pub mod rule;\n");
    write(
        &path,
        "b/src/lib.rs",
        "#[path = \"../../a/src/rule.rs\"]\npub mod rule;\n\
         #[test] fn edge() { assert!(rule::limit(4)); assert!(!rule::limit(3)); }\n",
    );
    // Package `a` is always compiled anew, `b` never: its unit of the file is reused.
    let search = cargo_shim(
        &path,
        "find . -name '*.rs' -exec touch -t 200001010000 {} + ; touch a/src/lib.rs",
    );
    let work = path.join("work");
    let run = command(
        &path,
        &[
            "--package",
            "a",
            "--also-test",
            "b",
            "--source-only",
            "--json",
            "--work-dir",
            work.to_str().unwrap(),
        ],
    )
    .env("PATH", search)
    .env("TMT_TEST_REAL_CARGO", env!("CARGO"))
    .output_within_limit()
    .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    // The tests of `b` kill every mutant of the rule: a survivor can only come from a
    // binary of `b` that holds the original.
    assert_eq!(
        report["findings"].as_array().map(Vec::len),
        Some(0),
        "{report:#}\n{stderr}"
    );
    assert!(
        report["mutants_not_evaluated"].as_u64().unwrap() > 0,
        "{report:#}\n{stderr}"
    );
    assert!(
        stderr.contains("cargo reused an earlier compilation"),
        "{stderr}"
    );
}

/// Under `--lib` the binary's own tests are not built: a test of `src/main.rs` changed
/// since the revision is no file the build has to compile, and the check of earlier
/// tests neither waits for it nor ends the campaign when the tests are put back.
#[cfg(unix)]
#[test]
fn a_test_of_a_target_left_out_of_the_build_neither_skips_nor_ends_the_check_of_earlier_tests() {
    let path = package("earlier-tests-lib-only");
    write(&path, ".gitignore", "target/\nCargo.lock\nwork/\n");
    write(
        &path,
        "src/lib.rs",
        "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn edge() {\n        assert!(super::limit(4));\n        assert!(!super::limit(3));\n    }\n}\n",
    );
    write(
        &path,
        "src/main.rs",
        "fn main() {\n    println!(\"{}\", campaign_example::limit(5));\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn five() {\n        assert!(campaign_example::limit(5));\n    }\n}\n",
    );
    git_in(&path, &["init", "-q"]);
    git_in(&path, &["add", "-A"]);
    git_in(&path, &["commit", "-q", "-m", "base"]);
    // The code stays; the library's test is weakened, and so is the binary's.
    write(
        &path,
        "src/lib.rs",
        "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn edge() {\n        assert!(super::limit(4));\n    }\n}\n",
    );
    write(
        &path,
        "src/main.rs",
        "fn main() {\n    println!(\"{}\", campaign_example::limit(5));\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn five() {\n        let _ = campaign_example::limit(5);\n    }\n}\n",
    );
    let work = path.join("work");
    let run = command(
        &path,
        &[
            "--lib",
            "--since",
            "HEAD",
            "--json",
            "--work-dir",
            work.to_str().unwrap(),
        ],
    )
    .output_within_limit()
    .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        !stderr.contains("was not rebuilt once its tests were put back"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("skipping weakened-test checks"),
        "{stderr}"
    );
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    assert_ne!(run.status.code(), Some(1), "{report:#}\n{stderr}");
    assert!(
        report["weakened_checks"]["skipped_reason"].is_null(),
        "{report:#}\n{stderr}"
    );
}

/// A build of the tests as they were that ends without the compiler refusing them (here
/// cargo reuses the binary of the tests as they are, twice) is a failed build: counted
/// with the others, besides the reason the check of earlier tests was skipped.
#[cfg(unix)]
#[test]
fn a_failed_build_of_the_tests_as_they_were_is_counted_as_a_failed_build() {
    let path = package("earlier-tests-failed-build");
    write(&path, ".gitignore", "target/\nCargo.lock\nwork/\nshim/\n");
    let lib = |asserts: &str| {
        format!(
            "pub fn limit(n: u32) -> bool {{\n    n > 3\n}}\n\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn edge() {{\n        assert!(super::limit(4));\n{asserts}    }}\n}}\n"
        )
    };
    write(
        &path,
        "src/lib.rs",
        &lib("        assert!(!super::limit(3));\n"),
    );
    git_in(&path, &["init", "-q"]);
    git_in(&path, &["add", "-A"]);
    git_in(&path, &["commit", "-q", "-m", "base"]);
    // The test is weakened since.
    write(&path, "src/lib.rs", &lib(""));
    // While the copy holds the tests as they were, no source is ever newer than a build.
    let search = cargo_shim(
        &path,
        "if grep -q 'limit(3)' src/lib.rs 2>/dev/null; then find . -name '*.rs' -exec touch -t 200001010000 {} +; fi",
    );
    let work = path.join("work");
    let run = command(
        &path,
        &[
            "--since",
            "HEAD",
            "--json",
            "--work-dir",
            work.to_str().unwrap(),
        ],
    )
    .env("PATH", search)
    .env("TMT_TEST_REAL_CARGO", env!("CARGO"))
    .output_within_limit()
    .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.contains("no binary of the tests as they were"),
        "{stderr}"
    );
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    assert_eq!(
        report["weakened_checks"]["skipped_reason"], "previous_tests_unable",
        "{report:#}\n{stderr}"
    );
    assert!(
        report["failed_builds"].as_u64().unwrap_or(0) >= 1,
        "{report:#}\n{stderr}"
    );
    assert_eq!(run.status.code(), Some(3), "{stderr}");
}

/// A module that a feature leaves out of the binary is in no unit that cargo builds,
/// although the binary has an artifact: a test of it changed since the revision is no
/// file the build of the earlier tests has to compile.
#[cfg(unix)]
#[test]
fn a_module_that_no_built_unit_reads_is_not_required_of_the_earlier_tests() {
    let path = package("earlier-tests-feature-off");
    write(
        &path,
        "Cargo.toml",
        "[package]\nname = \"campaign-example\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[workspace]\n[features]\nextra = []\n",
    );
    write(&path, ".gitignore", "target/\nCargo.lock\nwork/\n");
    write(
        &path,
        "src/lib.rs",
        "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n\n#[cfg(test)]\nmod tests;\n",
    );
    write(
        &path,
        "src/tests.rs",
        "#[test]\nfn edge() {\n    assert!(super::limit(4));\n    assert!(!super::limit(3));\n}\n",
    );
    write(
        &path,
        "src/main.rs",
        "#[cfg(feature = \"extra\")]\nmod extra;\n\nfn main() {}\n",
    );
    let extra = |body: &str| {
        format!(
            "pub fn five() -> bool {{\n    campaign_example::limit(5)\n}}\n\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn five() {{\n        {body}\n    }}\n}}\n"
        )
    };
    write(&path, "src/extra.rs", &extra("assert!(super::five());"));
    git_in(&path, &["init", "-q"]);
    git_in(&path, &["add", "-A"]);
    git_in(&path, &["commit", "-q", "-m", "base"]);
    // Both tests weakened since.
    write(
        &path,
        "src/tests.rs",
        "#[test]\nfn edge() {\n    assert!(super::limit(4));\n}\n",
    );
    write(&path, "src/extra.rs", &extra("let _ = super::five();"));
    let work = path.join("work");
    let run = command(
        &path,
        &[
            "--since",
            "HEAD",
            "--json",
            "--work-dir",
            work.to_str().unwrap(),
        ],
    )
    .output_within_limit()
    .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        !stderr.contains("was not rebuilt once its tests were put back"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("skipping weakened-test checks"),
        "{stderr}"
    );
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    assert_ne!(run.status.code(), Some(1), "{report:#}\n{stderr}");
    assert!(
        report["weakened_checks"]["skipped_reason"].is_null(),
        "{report:#}\n{stderr}"
    );
}

/// A mutant whose code the compiler refuses in another module than the one changed (a
/// constant that no longer fits the array type that uses it) is refused, not a failed
/// build: the run is complete.
#[test]
fn a_mutant_refused_in_another_module_is_unviable_not_a_failed_build() {
    let path = package("refused-elsewhere");
    write(
        &path,
        "src/lib.rs",
        "pub mod sizes;\npub mod table;\n\n#[test]\nfn the_table_has_eight_bytes() {\n    assert_eq!(table::ZEROS.len(), 8);\n    assert_eq!(sizes::LEN, 8);\n}\n",
    );
    write(
        &path,
        "src/sizes.rs",
        "pub const LEN: usize = 2 * 4;\n\npub fn double(n: usize) -> usize {\n    n * 2\n}\n\n#[test]\nfn three_doubled_is_six() {\n    assert_eq!(double(3), 6);\n}\n",
    );
    write(
        &path,
        "src/table.rs",
        "use crate::sizes::LEN;\n\npub const ZEROS: [u8; 8] = [0u8; LEN];\n",
    );
    let run = command(&path, &["--rebuild", "--json"])
        .output_within_limit()
        .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    assert_ne!(run.status.code(), Some(3), "{report:#}\n{stderr}");
    assert!(
        report["failed_builds"].as_u64().unwrap_or(0) == 0,
        "{report:#}\n{stderr}"
    );
    assert!(
        report["unviable_mutants"].as_u64().unwrap_or(0) >= 1,
        "{report:#}\n{stderr}"
    );
}

/// A mutant that the compiler refuses in a file the crate includes by an absolute path
/// (`CARGO_MANIFEST_DIR`, which names the work copy) is refused, not a failed build.
#[test]
fn a_mutant_refused_in_a_file_included_by_absolute_path_is_unviable() {
    let path = package("refused-included");
    write(
        &path,
        "src/lib.rs",
        "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/rules.rs\"));\n\npub fn double(n: usize) -> usize {\n    n * 2\n}\n\n#[test]\nfn the_header_has_eight_bytes() {\n    assert_eq!(HEADER.len(), 8);\n    assert_eq!(double(3), 6);\n}\n",
    );
    write(
        &path,
        "src/rules.rs",
        "pub const HEADER: [u8; 8] = [0; 2 * 4];\n",
    );
    let run = command(&path, &["--rebuild", "--json"])
        .output_within_limit()
        .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    assert_ne!(run.status.code(), Some(3), "{report:#}\n{stderr}");
    assert!(
        report["failed_builds"].as_u64().unwrap_or(0) == 0,
        "{report:#}\n{stderr}"
    );
    assert!(
        report["unviable_mutants"].as_u64().unwrap_or(0) >= 1,
        "{report:#}\n{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn a_read_only_workspace_is_instrumented_and_mutated_in_the_copy() {
    use std::os::unix::fs::PermissionsExt;
    let path = package("read-only-sources");
    let read_only = |mode: u32| {
        for file in ["Cargo.toml", "src/lib.rs"] {
            fs::set_permissions(path.join(file), fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    read_only(0o444);
    for mode in [&[][..], &["--source-only"][..]] {
        let run = command(&path, &["--lines", "src/lib.rs:1", "--quiet", "--json"])
            .args(mode)
            .output_within_limit()
            .unwrap();
        let report = json(&run, 0);
        assert_eq!(report["mutants_killed"], 2, "{mode:?}");
    }
    assert_eq!(
        fs::metadata(path.join("src/lib.rs"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
    read_only(0o644);
}

/// A container whose user does not own the mounted repository gives git its
/// `safe.directory` by `GIT_CONFIG_COUNT`; git's own test switch makes every repository
/// look owned by someone else, as it does there.
#[test]
fn git_index_reads_a_repository_that_injected_configuration_declares_safe() {
    let path = package("git-index-injected-config");
    let git = |args: &[&str]| {
        let output = common::git_command(&path).args(args).output().unwrap();
        assert!(output.status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    let run = |safe: bool| {
        let mut command = command(
            &path,
            &[
                "--source-only",
                "--lines",
                "src/lib.rs:1",
                "--git-index",
                "--quiet",
                "--json",
            ],
        );
        command.env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");
        if safe {
            command
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "safe.directory")
                .env("GIT_CONFIG_VALUE_0", "*");
        } else {
            command.env_remove("GIT_CONFIG_COUNT");
        }
        command.output_within_limit().unwrap()
    };
    // Without the declaration git refuses the repository, which shows that the switch
    // works with this git.
    let refused = run(false);
    assert_ne!(refused.status.code(), Some(0));
    let report = json(&run(true), 0);
    assert_eq!(report["mutants_killed"], 2);
}

#[test]
fn a_checkpoint_not_reused_names_the_variables_that_changed() {
    let path = package("checkpoint-environment");
    let args = [
        "--source-only",
        "--lines",
        "src/lib.rs:1",
        "--checkpoint",
        "--json",
    ];
    let run = |env: &[(&str, &str)]| {
        let mut command = command(&path, &args);
        command.env_remove("TMT_CHECK_SETTING");
        for (name, value) in env {
            command.env(name, value);
        }
        command.output_within_limit().unwrap()
    };
    let reused = |run: &Output| json(run, 0)["checkpoint_reused"].as_u64().unwrap_or(0);
    let first = run(&[("SHLVL", "1"), ("TMT_TRACE", "/nowhere")]);
    assert_eq!(reused(&first), 0);
    // What cargo-tmt sets for its tests itself is not the campaign's.
    let again = run(&[("SHLVL", "1"), ("TMT_TRACE", "/elsewhere")]);
    assert_eq!(reused(&again), 2);
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(!stderr.contains("other inputs"), "{stderr}");
    // A variable that a build or a test could read: not the same campaign, and the
    // run says why, without the values.
    let changed = run(&[("SHLVL", "2"), ("TMT_CHECK_SETTING", "secret-value")]);
    assert_eq!(reused(&changed), 0);
    let stderr = String::from_utf8_lossy(&changed.stderr);
    assert!(
        stderr.contains(
            "tmt: checkpoint: the last run it records was of other inputs, whose results are not reused (changed: the environment variables SHLVL, TMT_CHECK_SETTING)"
        ),
        "{stderr}"
    );
    let checkpoint = json(&changed, 0)["analysis"]["checkpoint"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        !fs::read_to_string(&checkpoint)
            .unwrap()
            .contains("secret-value")
    );
}

/// On Unix a backslash is a character of a file name: `src/a\b.rs` (which `#[path]`
/// can name) is not `src/a/b.rs`, and the scope of one does not take in the other.
#[cfg(unix)]
#[test]
fn a_backslash_in_a_unix_file_name_does_not_select_another_file() {
    let path = package("backslash-file-name");
    write(
        &path,
        "src/lib.rs",
        "#[path = \"a\\\\b.rs\"]\npub mod odd;\npub mod a;\n",
    );
    write(
        &path,
        "src/a\\b.rs",
        "pub fn odd(x: u32) -> bool {\n    x > 3\n}\n#[test]\nfn odd_edges() {\n    assert!(odd(4) && !odd(3));\n}\n",
    );
    write(&path, "src/a/mod.rs", "pub mod b;\n");
    write(
        &path,
        "src/a/b.rs",
        "pub fn plain(x: u32) -> bool {\n    x > 3\n}\n",
    );
    let run = command(
        &path,
        &[
            "--source-only",
            "--lines",
            "src/a\\b.rs",
            "--quiet",
            "--json",
        ],
    )
    .output_within_limit()
    .unwrap();
    let report = json(&run, 0);
    let text = report.to_string();
    assert!(!text.contains("src/a/b.rs"), "{text}");
    assert!(report["mutants_killed"].as_u64().unwrap() > 0, "{text}");
}

/// Writes a workspace whose crate calls a proc macro that reports a failure of what it
/// depends on (a database out of connections, here a file that exists) through
/// `compile_error!` at its call, as an online `sqlx::query!` does. Returns the file.
fn with_an_outside_service(path: &Path, lib: &str) -> PathBuf {
    let down = path.with_extension("service-down");
    let _ = fs::remove_file(&down);
    write(
        path,
        "Cargo.toml",
        "[package]\nname = \"campaign-example\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[dependencies]\nservice = { path = \"service\" }\n\n[workspace]\nmembers = [\"service\"]\n",
    );
    write(
        path,
        "service/Cargo.toml",
        "[package]\nname = \"service\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n",
    );
    write(
        path,
        "service/src/lib.rs",
        &format!(
            "use proc_macro::TokenStream;\n\n/// The number of the port, or the failure to reach the service, said at the call. A\n/// service that is down for one call only is up again after it (`.once`).\n#[proc_macro]\npub fn port(_: TokenStream) -> TokenStream {{\n    if std::path::Path::new({down:?}).exists() {{\n        if std::path::Path::new(&format!(\"{{}}.once\", {down:?})).exists() {{\n            let _ = std::fs::remove_file({down:?});\n        }}\n        return \"compile_error!(\\\"error communicating with database: too many clients already\\\")\".parse().unwrap();\n    }}\n    \"5432u16\".parse().unwrap()\n}}\n"
        ),
    );
    write(
        path,
        "src/lib.rs",
        &lib.replace("DOWN", &format!("{down:?}")),
    );
    down
}

/// A proc macro that reports a failure of its service at its call makes a build of a
/// mutant fail with an error at the workspace's code that has no rustc code. With the
/// service still down for the code without the change, that is no refusal of the
/// mutant: the mutants are not evaluated and the run is incomplete (exit 3), never
/// counted as unviable.
#[test]
fn a_proc_macro_that_cannot_reach_its_service_does_not_make_mutants_unviable() {
    let path = package("refusal-outside-service");
    // The service goes down once the tests of the code as it is have run.
    let down = with_an_outside_service(
        &path,
        "pub fn port() -> u16 {\n    service::port!()\n}\n\npub fn double(n: u32) -> u32 {\n    n * 2\n}\n\n#[test]\nfn two_doubled_is_four() {\n    assert_eq!(double(2), 4);\n    assert_eq!(port(), 5432);\n    std::fs::write(DOWN, \"\").unwrap();\n}\n",
    );
    let run = command(&path, &["--source-only", "--json"])
        .output_within_limit()
        .unwrap();
    let _ = fs::remove_file(&down);
    let stderr = String::from_utf8_lossy(&run.stderr);
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    assert_eq!(run.status.code(), Some(3), "{report:#}\n{stderr}");
    assert_eq!(
        report["unviable_mutants"].as_u64().unwrap_or(0),
        0,
        "{report:#}\n{stderr}"
    );
    assert!(
        report["failed_builds"].as_u64().unwrap_or(0) >= 1
            && report["mutants_not_evaluated"].as_u64().unwrap_or(0) >= 1,
        "{report:#}\n{stderr}"
    );
    assert!(
        stderr.contains("too many clients already") && stderr.contains("without the change"),
        "{stderr}"
    );
}

/// A service that a proc macro reaches and that is down for one build only: the build of
/// the code without the change goes through, and so does the second build of the mutant,
/// which is then evaluated as any other.
#[test]
fn a_mutant_whose_build_met_a_service_down_for_a_moment_is_evaluated() {
    let path = package("refusal-service-down-once");
    // Each run of the tests takes the service down for the next build.
    let down = with_an_outside_service(
        &path,
        "pub fn port() -> u16 {\n    service::port!()\n}\n\npub fn double(n: u32) -> u32 {\n    n * 2\n}\n\n#[test]\nfn two_doubled_is_four() {\n    assert_eq!(double(2), 4);\n    assert_eq!(port(), 5432);\n    std::fs::write(DOWN, \"\").unwrap();\n}\n",
    );
    let once = PathBuf::from(format!("{}.once", down.display()));
    fs::write(&once, "").unwrap();
    let run = command(&path, &["--source-only", "--json"])
        .output_within_limit()
        .unwrap();
    let _ = fs::remove_file(&down);
    let _ = fs::remove_file(&once);
    let stderr = String::from_utf8_lossy(&run.stderr);
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    let count = |name: &str| report[name].as_u64().unwrap_or(0);
    assert_eq!(
        (
            count("unviable_mutants"),
            count("failed_builds"),
            count("mutants_not_evaluated")
        ),
        (0, 0, 0),
        "{report:#}\n{stderr}"
    );
    assert!(
        report["mutants_run"].as_u64().unwrap_or(0) >= 1,
        "{report:#}\n{stderr}"
    );
    assert_ne!(run.status.code(), Some(3), "{report:#}\n{stderr}");
}

/// When the build that puts the tests as they are back fails (here cargo itself fails
/// once the tests as they were have been built), the run does not end in an error that
/// loses what was found: it reports what it has, counts the failed build, leaves the
/// rest not evaluated and exits 3, without claiming to be interrupted.
#[cfg(unix)]
#[test]
fn a_failed_build_putting_the_tests_back_still_gives_a_partial_report() {
    let path = package("tests-put-back-failed-build");
    write(
        &path,
        ".gitignore",
        "target/\nCargo.lock\nwork/\nshim/\nseen\n",
    );
    let lib = |asserts: &str| {
        format!(
            "pub fn limit(n: u32) -> bool {{\n    n > 3\n}}\n\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn edge() {{\n        assert!(super::limit(4));\n{asserts}    }}\n}}\n"
        )
    };
    write(
        &path,
        "src/lib.rs",
        &lib("        assert!(!super::limit(3));\n"),
    );
    git_in(&path, &["init", "-q"]);
    git_in(&path, &["add", "-A"]);
    git_in(&path, &["commit", "-q", "-m", "base"]);
    // The test is weakened since.
    write(&path, "src/lib.rs", &lib(""));
    // Once the tests as they were have been built, cargo fails.
    let seen = path.join("seen");
    let search = cargo_shim(
        &path,
        &format!(
            "if grep -q 'limit(3)' src/lib.rs 2>/dev/null; then touch {seen:?}; elif [ -f {seen:?} ]; then echo 'error: failed to get a lock' >&2; exit 101; fi"
        ),
    );
    let work = path.join("work");
    let run = command(
        &path,
        &[
            "--since",
            "HEAD",
            "--json",
            "--work-dir",
            work.to_str().unwrap(),
        ],
    )
    .env("PATH", search)
    .env("TMT_TEST_REAL_CARGO", env!("CARGO"))
    .output_within_limit()
    .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        seen.exists(),
        "the tests as they were were not built\n{stderr}"
    );
    assert!(
        stderr.contains("not rebuilt once its tests were put back"),
        "{stderr}"
    );
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    assert!(
        report["failed_builds"].as_u64().unwrap_or(0) >= 1,
        "{report:#}\n{stderr}"
    );
    assert_ne!(report["interrupted"], true, "{report:#}\n{stderr}");
    assert_eq!(run.status.code(), Some(3), "{report:#}\n{stderr}");
}

/// With `--rebuild`, a probe that could not be evaluated is tried from the source, and
/// only it: the probes of the same site that ran keep their verdicts (a survivor among
/// them stays reported) and are not counted a second time from the source, and the same
/// survivor is not reported twice.
#[test]
fn a_site_evaluated_again_from_the_source_is_counted_once() {
    let path = package("rebuild-partly-unable");
    // The tests of `limit` leave its boundary open; a negated comparison cannot be
    // evaluated as a probe (the run says so through `TMT_UNABLE`).
    write(
        &path,
        "src/lib.rs",
        "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn far_from_the_edge() {\n        if std::env::var(\"TMT_MUTANT\").is_ok_and(|mutant| mutant.ends_with(\":neg\")) {\n            if let Some(mark) = std::env::var_os(\"TMT_UNABLE\") {\n                let _ = std::fs::remove_file(mark);\n            }\n        }\n        assert!(super::limit(10));\n        assert!(!super::limit(0));\n    }\n}\n",
    );
    let run = command(&path, &["--rebuild", "-j", "1", "--json"])
        .output_within_limit()
        .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    let count = |name: &str| report[name].as_u64().unwrap_or(0);
    // What the progress said: probes run, probes not evaluated, source mutants built.
    let said = |before: &str, after: &str| -> u64 {
        let line = stderr
            .lines()
            .find(|line| line.starts_with(before) && line.contains(after))
            .unwrap_or_else(|| panic!("no `{before}`\n{stderr}"));
        let end = line.find(after).unwrap();
        let number = line[..end].rsplit([' ', '(']).next().unwrap();
        number.parse().unwrap_or_else(|_| panic!("{line}"))
    };
    let probes = said("tmt: evaluating ", " mutant(s)");
    let unable = said("tmt: mutants: ", " unevaluated");
    let built = said("tmt: evaluating ", " source mutant(s)");
    assert!(unable >= 1 && built >= 1, "{stderr}");
    let counted = count("mutants_run") + count("mutants_not_evaluated") + count("unviable_mutants");
    // Counted once: the negation that could not be evaluated as a probe is built from
    // the source as `!(n > 3)`, and nothing else is (which would make `probes - unable +
    // built` with more built).
    assert_eq!(
        (counted, built),
        (probes, unable),
        "{counted} of {probes} probes ({unable} unable) and {built} built\n{report:#}\n{stderr}"
    );
    assert_eq!(
        count("mutants_run"),
        count("mutants_killed") + count("mutants_survived"),
        "{report:#}"
    );
    // The open boundary that the probes found is reported, once, and nothing of the
    // source beside it.
    let findings = report["findings"].as_array().unwrap();
    let kinds: Vec<&str> = findings
        .iter()
        .map(|finding| finding["kind"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(kinds.len(), 1, "{report:#}");
    assert_ne!(kinds[0], "survivor", "{report:#}");
}

#[test]
fn review_checkpoint_tracks_external_manifest() {
    check_manifest_change("checkpoint-manifest", false);
}

#[test]
fn review_checkpoint_tracks_inherited_manifest() {
    check_manifest_change("checkpoint-inherited", true);
}

fn check_manifest_change(name: &str, inherited: bool) {
    let path = package(name);
    let external = package(&format!("{name}-external"));
    let helper = external.join("helper");
    let header = "[package]\nname='helper'\nversion='0.1.0'\n";
    if inherited {
        write(
            &helper,
            "Cargo.toml",
            &format!("{header}description.workspace=true\n"),
        );
    }
    let manifest = |description: &str| {
        if inherited {
            write(
                &external,
                "Cargo.toml",
                &format!(
                    "[workspace]\nmembers=['helper']\n[workspace.package]\ndescription='{description}'\n"
                ),
            );
        } else {
            write(
                &helper,
                "Cargo.toml",
                &format!("{header}description='{description}'\n[workspace]\n"),
            );
        }
    };
    manifest("loose");
    write(
        &helper,
        "src/lib.rs",
        r#"pub fn check(x: u32) { if env!("CARGO_PKG_DESCRIPTION") == "strict" { assert_eq!(x, 9); } }"#,
    );
    write(
        &path,
        "Cargo.toml",
        &format!(
            "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[workspace]\n[dependencies]\nhelper={{path='../{name}-external/helper'}}\n"
        ),
    );
    write(
        &path,
        "src/lib.rs",
        "pub fn value() -> u32 { 9 }\n#[test] fn check() { helper::check(value()); }\n",
    );
    let run = || {
        command(
            &path,
            &[
                "--source-only",
                "--lines",
                "src/lib.rs:1",
                "--checkpoint",
                "--quiet",
                "--json",
            ],
        )
        .output_within_limit()
        .unwrap()
    };
    json(&run(), 2);
    assert!(json(&run(), 2)["checkpoint_reused"].as_u64().unwrap() > 0);
    manifest("strict");
    assert_eq!(
        json(&run(), 0)["checkpoint_reused"]
            .as_u64()
            .unwrap_or_default(),
        0
    );
}
