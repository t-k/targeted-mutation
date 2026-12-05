//! Runs the `tmt` binary on fixture crates built to mislead the analysis: code that the
//! injected runtime itself runs, types whose operators disagree with each other.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::fixture_command;
use serde_json::Value;

/// Copies a fixture into this test's own directory.
fn fixture(name: &str, test: &str) -> PathBuf {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(name);
    let to = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = fs::remove_dir_all(&to);
    copy(&from, &to);
    to
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == "target" || name == "Cargo.lock" {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &to.join(name));
        } else {
            fs::copy(entry.path(), to.join(name)).unwrap();
        }
    }
}

/// The report of a run that has to end by itself: a run that waits for ever is stopped
/// and fails the test.
fn report(dir: &Path, args: &[&str]) -> (i32, Value) {
    let out = dir.join("tmt-report.json");
    let mut child = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(dir)
        .args(["--quiet", "--json-out"])
        .arg(&out)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(600) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the run did not end");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = fs::read_to_string(&out).unwrap_or_else(|e| panic!("no report ({e}): {status}"));
    let value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}):\n{text}"));
    (status.code().unwrap(), value)
}

fn codes(report: &Value, list: &str) -> Vec<String> {
    report[list]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["code"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn a_crate_with_instrumented_code_under_its_global_allocator_is_analysed_to_the_end() {
    let dir = fixture("allocating", "soundness-allocating");
    let (code, found) = report(&dir, &[]);
    // `is_large` is asked by the allocator for every allocation, those the runtime makes
    // while it records included. Its mutants are run and found out by the tests.
    assert_eq!(code, 0, "{found:#}");
    assert_eq!(found["mutants_survived"], 0, "{found:#}");
    assert_eq!(found["mutants_timed_out"], 0, "{found:#}");
    assert_eq!(found["mutants_not_evaluated"], 0, "{found:#}");
    assert!(found["mutants_killed"].as_u64().unwrap() >= 5, "{found:#}");
    assert_eq!(found["unreached"].as_array().unwrap().len(), 0, "{found:#}");
    assert_eq!(found["findings"].as_array().unwrap().len(), 0, "{found:#}");
    // The statements of the allocator itself get no probe. They are not dropped: they
    // are listed among what needs a build of its own.
    assert_eq!(found["mutants_not_built"], 2, "{found:#}");
    let mut skipped = codes(&found, "skipped");
    skipped.sort();
    assert_eq!(
        skipped,
        [
            "BYTES.fetch_add(layout.size(), Ordering::Relaxed);",
            "LARGE.fetch_add(1, Ordering::Relaxed);"
        ],
        "{found:#}"
    );
    assert!(
        found["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["reason"] == "requires_source_rebuild"),
        "{found:#}"
    );

    // Built from the source they are run like any other mutant, and the tests that
    // count allocations find them out.
    let (code, built) = report(&dir, &["--rebuild"]);
    assert_eq!(code, 0, "{built:#}");
    assert_eq!(built["mutants_not_built"], 0, "{built:#}");
    assert_eq!(built["mutants_survived"], 0, "{built:#}");
    assert_eq!(
        built["mutants_killed"].as_u64().unwrap(),
        found["mutants_killed"].as_u64().unwrap() + 2,
        "{built:#}"
    );
}

fn findings_at<'a>(report: &'a Value, code: &str) -> Vec<&'a Value> {
    report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| finding["code"] == code)
        .collect()
}

#[test]
fn a_guard_of_unequal_operands_hides_no_gap_of_a_type_whose_order_disagrees() {
    let dir = fixture("disagreeing", "soundness-disagreeing");
    let (code, found) = report(&dir, &[]);
    assert_eq!(code, 2, "{found:#}");
    // `Release`: `!=` looks at the label, the order does not. Two releases of one number
    // pass the guard, and there `>` and `>=` part. No test has such a pair, so the
    // mutant passes them all: that is reported.
    // The same type under the name of a float (`type f64 = Release;`) is no float: its
    // gap is reported too.
    let of_releases = findings_at(&found, "theirs > ours");
    assert_eq!(of_releases.len(), 2, "{found:#}");
    for finding in &of_releases {
        assert_eq!(finding["kind"], "input_gap", "{found:#}");
        assert_eq!(
            finding["survivors"],
            serde_json::json!(["`theirs >= ours`"]),
            "{found:#}"
        );
        assert_eq!(finding["verified"], true, "{found:#}");
    }
    // Numbers: the guard does rule out the equal case. Nothing is asked for, and
    // nothing passed the tests.
    assert!(
        findings_at(&found, "bid > standing").is_empty(),
        "{found:#}"
    );
    assert_eq!(found["findings"].as_array().unwrap().len(), 2, "{found:#}");

    // The test that was missing closes the gap.
    let lib = dir.join("src/lib.rs");
    let text = fs::read_to_string(&lib).unwrap();
    let marker = "    // No test compares two releases of one number with different labels.\n";
    assert!(text.contains(marker));
    let text = text.replace(
        marker,
        "    #[test]\n    fn another_label_of_the_same_number_does_not_supersede() {\n        assert!(!supersedes(release(1, 1), release(1, 0)));\n        assert!(!aliased::supersedes(release(1, 1), release(1, 0)));\n    }\n\n",
    );
    fs::write(&lib, text).unwrap();
    let (code, closed) = report(&dir, &[]);
    assert_eq!(code, 0, "{closed:#}");
    assert!(
        closed["findings"].as_array().unwrap().is_empty(),
        "{closed:#}"
    );
}
