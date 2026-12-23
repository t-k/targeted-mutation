mod common;

use common::OutputWithinLimit;

use std::fs;
use std::path::{Path, PathBuf};

fn temp_crate(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tmt-initial-eta-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"eta-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "// line 1: comment only\n\
         pub fn add_positive(a: i32, b: i32) -> i32 {\n\
             if a > 10 { a + b } else { b }\n\
         }\n\
         #[cfg(test)]\n\
         mod tests {\n\
             use super::*;\n\
             #[test]\n\
             fn checks_add_positive() {\n\
                 assert_eq!(add_positive(11, 3), 14);\n\
                 assert_eq!(add_positive(10, 3), 3);\n\
                 assert_eq!(add_positive(9, 3), 3);\n\
             }\n\
         }\n",
    )
    .unwrap();
    dir
}

fn run_tmt(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let output = common::fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg("tmt")
        .arg(dir)
        .args(args)
        .output_within_limit()
        .expect("run cargo-tmt");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn find_estimate_line<'a>(stderr: &'a str, label: &str) -> Option<&'a str> {
    stderr
        .lines()
        .find(|line| line.starts_with("tmt: evaluating ") && line.contains(label))
}

#[test]
fn e2e_initial_eta_emits_for_probe_and_source_only_and_respects_quiet() {
    let dir = temp_crate("main");

    // 1. Default probe mode emits initial ETA with jobs=1, baseline build/test, and est.
    let (code, _, stderr) = run_tmt(&dir, &[]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let line = find_estimate_line(&stderr, "mutant(s)")
        .unwrap_or_else(|| panic!("expected initial ETA line in stderr:\n{stderr}"));
    assert!(line.contains("(jobs=1, baseline build="), "line: {line}");
    assert!(line.contains(", test="), "line: {line}");
    assert!(line.contains(", est. ~"), "line: {line}");
    assert!(line.ends_with(", excluding timeouts)..."), "line: {line}");

    // Parse mutant count from `tmt: evaluating N mutant(s) ...` to verify `-j` clamping.
    let total: usize = line
        .strip_prefix("tmt: evaluating ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("failed to parse mutant count from: {line}"));
    assert!(total >= 1, "expected at least 1 mutant, got {total}");

    // 2. `-j` larger than total mutants clamps effective `jobs=` to `total`.
    let oversized_jobs = (total + 5).to_string();
    let (code, _, stderr) = run_tmt(&dir, &["-j", &oversized_jobs]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let line = find_estimate_line(&stderr, "mutant(s)")
        .unwrap_or_else(|| panic!("expected initial ETA line in stderr:\n{stderr}"));
    assert!(
        line.contains(&format!("(jobs={total}, baseline build=")),
        "expected jobs clamped to {total}, got: {line}"
    );

    // 3. `--quiet` suppresses the initial ETA line.
    let (code, _, stderr) = run_tmt(&dir, &["--quiet"]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert!(
        !stderr.contains("tmt: evaluating "),
        "expected no initial ETA under --quiet, stderr:\n{stderr}"
    );

    // 4. `--source-only` emits source mutant initial ETA with jobs=1.
    let (code, _, stderr) = run_tmt(&dir, &["--source-only"]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let line = find_estimate_line(&stderr, "source mutant(s)")
        .unwrap_or_else(|| panic!("expected source mutant initial ETA line in stderr:\n{stderr}"));
    assert!(line.contains("(jobs=1, baseline build="), "line: {line}");
    assert!(line.contains(", test="), "line: {line}");
    assert!(line.contains(", est. ~"), "line: {line}");

    // 5. Zero mutation sites (comment-only line) emits no initial ETA line.
    let (code, _, stderr) = run_tmt(&dir, &["--lines", "src/lib.rs:1"]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert!(
        !stderr.contains("tmt: evaluating "),
        "expected no initial ETA for zero mutants, stderr:\n{stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn e2e_unmatched_lines_fails_before_creating_work_dir() {
    let dir = temp_crate("unmatched-lines");
    let work_dir = dir.join("should-not-exist-work");
    let work_dir_str = work_dir.to_string_lossy().into_owned();

    let (code, _, stderr) = run_tmt(
        &dir,
        &[
            "--work-dir",
            &work_dir_str,
            "--lines",
            "src/does_not_exist.rs:1",
            "--quiet",
        ],
    );
    assert_eq!(code, 1, "stderr:\n{stderr}");
    assert!(
        stderr.contains("did not match any file"),
        "expected unmatched-file diagnostic, stderr:\n{stderr}"
    );
    assert!(
        !work_dir.exists(),
        "unmatched --lines should fail before creating work_dir: {}",
        work_dir.display()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn e2e_initial_eta_skips_fully_cached_checkpoint_resume() {
    let dir = temp_crate("checkpoint-resume");
    let work_dir = dir.join("work");
    let work_dir_str = work_dir.to_string_lossy().into_owned();

    // First run populates the checkpoint and emits the initial ETA.
    let (code, _, stderr1) = run_tmt(&dir, &["--checkpoint", "--work-dir", &work_dir_str]);
    assert_eq!(code, 0, "stderr1:\n{stderr1}");
    assert!(
        find_estimate_line(&stderr1, "mutant(s)").is_some(),
        "expected initial ETA on first checkpoint run, stderr1:\n{stderr1}"
    );

    // Second run with the same checkpoint has 0 uncached mutants -> no initial ETA.
    let (code, _, stderr2) = run_tmt(&dir, &["--checkpoint", "--work-dir", &work_dir_str]);
    assert_eq!(code, 0, "stderr2:\n{stderr2}");
    assert!(
        !stderr2.contains("tmt: evaluating "),
        "expected no initial ETA when all mutants are cached, stderr2:\n{stderr2}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn e2e_source_only_eta_excludes_disabled_cfg_candidates() {
    let dir = std::env::temp_dir().join(format!("tmt-initial-eta-cfg-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"eta-cfg-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\nextra = []\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "pub fn always(x: i32) -> i32 { x + 1 }\n\
         #[cfg(feature = \"extra\")]\n\
         pub fn gated(a: i32, b: i32) -> i32 {\n\
             if a > 10 { a + b } else { b }\n\
         }\n\
         #[cfg(test)]\n\
         mod tests {\n\
             use super::*;\n\
             #[test]\n\
             fn checks_always() {\n\
                 assert_eq!(always(1), 2);\n\
             }\n\
             #[cfg(feature = \"extra\")]\n\
             #[test]\n\
             fn checks_gated() {\n\
                 assert_eq!(gated(11, 3), 14);\n\
                 assert_eq!(gated(10, 3), 3);\n\
                 assert_eq!(gated(9, 3), 3);\n\
             }\n\
         }\n",
    )
    .unwrap();

    // Selecting only disabled #[cfg(feature = "extra")] lines -> 0 built candidates -> no ETA.
    let (code, _, stderr_disabled) = run_tmt(&dir, &["--source-only", "--lines", "src/lib.rs:3-5"]);
    assert_eq!(code, 3, "stderr:\n{stderr_disabled}");
    assert!(
        !stderr_disabled.contains("tmt: evaluating "),
        "expected no initial ETA for disabled cfg-only source candidates, stderr:\n{stderr_disabled}"
    );

    // Enabling --features extra -> source candidates are built -> ETA emitted.
    let (code, _, stderr_enabled) = run_tmt(
        &dir,
        &[
            "--source-only",
            "--features",
            "extra",
            "--lines",
            "src/lib.rs:3-5",
        ],
    );
    assert_eq!(code, 0, "stderr:\n{stderr_enabled}");
    assert!(
        find_estimate_line(&stderr_enabled, "source mutant(s)").is_some(),
        "expected source mutant initial ETA when feature is enabled, stderr:\n{stderr_enabled}"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// The line with the estimate for the source mutants, and what it says: how many there are,
/// and the seconds of the first build and of the lower end of the estimate.
fn source_estimate(stderr: &str) -> (&str, f64, f64, f64) {
    let line = find_estimate_line(stderr, "source mutant(s)")
        .unwrap_or_else(|| panic!("expected source mutant initial ETA line in stderr:\n{stderr}"));
    assert!(line.ends_with(", excluding timeouts)..."), "line: {line}");
    let after = |text: &str| line.split_once(text).unwrap().1;
    let seconds = |text: &str| -> f64 {
        let word = text.split([' ', ',', ')']).next().unwrap();
        let (minutes, rest) = word
            .trim_start_matches('<')
            .split_once('m')
            .unwrap_or(("0", word.trim_start_matches('<')));
        minutes.parse::<f64>().unwrap() * 60.0 + rest.trim_end_matches('s').parse::<f64>().unwrap()
    };
    let count = after("evaluating ").split(' ').next().unwrap();
    (
        line,
        count.parse().unwrap(),
        seconds(after("baseline build=")),
        seconds(after("est. ~")),
    )
}

/// A dependency is compiled once, not for every mutant: its time is not part of what the
/// mutants are estimated to take.
#[test]
fn e2e_source_only_eta_leaves_out_what_only_the_first_build_compiles() {
    let dir = temp_crate("dependency");
    let slow = dir.with_file_name(format!("tmt-initial-eta-slow-{}", std::process::id()));
    let _ = fs::remove_dir_all(&slow);
    fs::create_dir_all(slow.join("src")).unwrap();
    fs::write(
        slow.join("Cargo.toml"),
        "[package]\nname = \"slow\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(slow.join("src/lib.rs"), "").unwrap();
    fs::write(
        slow.join("build.rs"),
        "fn main() {\n    std::thread::sleep(std::time::Duration::from_secs(20));\n}\n",
    )
    .unwrap();
    let manifest = dir.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        format!("{text}\n[dependencies]\nslow = {{ path = {slow:?} }}\n"),
    )
    .unwrap();

    let (code, _, stderr) = run_tmt(&dir, &["--source-only", "--lines", "src/lib.rs:3"]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let (line, count, build, least) = source_estimate(&stderr);
    assert!(build >= 20.0, "line: {line}");
    // With the first build for each of them it would be more.
    assert!(least < 20.0 * count, "line: {line}");

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&slow);
}

/// The tests of another package that uses the mutated one are compiled for every mutant, and
/// so is what lies between the two: their time is part of the estimate.
#[test]
fn e2e_source_only_eta_counts_the_packages_that_use_the_mutated_one() {
    const NAP: f64 = 2.0;
    let dir = temp_crate("users");
    let write = |path: &str, text: &str| {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let manifest = |name: &str, more: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{more}")
    };
    write(
        "Cargo.toml",
        &manifest(
            "eta-demo",
            "[workspace]\nmembers = [\"nap\", \"between\", \"user\"]\n",
        ),
    );
    // A crate that takes its time to compile: a macro in it sleeps.
    write(
        "nap/Cargo.toml",
        &manifest("nap", "[lib]\nproc-macro = true\n"),
    );
    write(
        "nap/src/lib.rs",
        &format!(
            "#[proc_macro]\npub fn nap(_: proc_macro::TokenStream) -> proc_macro::TokenStream {{\n    std::thread::sleep(std::time::Duration::from_secs({NAP}));\n    Default::default()\n}}\n"
        ),
    );
    write(
        "between/Cargo.toml",
        &manifest(
            "between",
            "[dependencies]\neta-demo = { path = \"..\" }\nnap = { path = \"../nap\" }\n",
        ),
    );
    write(
        "between/src/lib.rs",
        "nap::nap!();\npub use eta_demo::add_positive;\n",
    );
    write(
        "user/Cargo.toml",
        &manifest(
            "user",
            "[dependencies]\nbetween = { path = \"../between\" }\nnap = { path = \"../nap\" }\n",
        ),
    );
    write("user/src/lib.rs", "");
    write(
        "user/tests/uses.rs",
        "nap::nap!();\n#[test]\nfn uses() {\n    assert_eq!(between::add_positive(11, 3), 14);\n}\n",
    );
    std::thread::scope(|scope| {
        for (nth, tests) in [&["--also-test", "user"][..], &["--dependents"]]
            .into_iter()
            .enumerate()
        {
            let dir = &dir;
            scope.spawn(move || {
                let work = dir.with_file_name(format!(
                    "tmt-initial-eta-users-work-{nth}-{}",
                    std::process::id()
                ));
                let mut args = vec!["-p", "eta-demo", "--source-only", "--lines", "src/lib.rs:3"];
                args.extend(["--work-dir", work.to_str().unwrap()]);
                args.extend(tests);
                let (code, _, stderr) = run_tmt(dir, &args);
                assert_eq!(code, 0, "stderr:\n{stderr}");
                let (line, count, build, least) = source_estimate(&stderr);
                assert!(build >= 2.0 * NAP, "line: {line}");
                // Both naps, one after the other, for each mutant (less what is rounded off).
                assert!(least >= 1.9 * NAP * count, "{tests:?}: {line}");
                let _ = fs::remove_dir_all(&work);
            });
        }
    });
    let _ = fs::remove_dir_all(&dir);
}
