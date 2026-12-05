//! A build that ends without the compiler judging the code (stopped at its time limit,
//! killed, or answered by cargo with a binary of other source even after the retry)
//! leaves its mutant unevaluated, and a run with one cannot pass, in every mode: not
//! only under `--source-only`, but also where the other mutants are run as probes.
#![cfg(unix)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::fixture_command;
use serde_json::Value;

fn write(path: &Path, relative: &str, content: &str) {
    let path = path.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// A package whose `positive` is run as probes and whose constant needs a build of its
/// own (the operands of `2 + 1` are both literals); its tests kill every mutant of both.
fn package(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if path.exists() {
        fs::remove_dir_all(&path).unwrap();
    }
    write(
        &path,
        "Cargo.toml",
        "[package]\nname = \"stopped-builds\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[workspace]\n",
    );
    write(&path, ".gitignore", "target/\nCargo.lock\nwork/\nshim/\n");
    write(&path, "src/lib.rs", LIB);
    path
}

const LIB: &str = "pub const LIMIT: u32 = 2 + 1;\n\
                   pub fn positive(x: i32) -> bool { x > 0 }\n\
                   #[test] fn limit() { assert_eq!(LIMIT, 3); }\n\
                   #[test] fn sign() { assert!(positive(1)); assert!(!positive(0)); assert!(!positive(-1)); }\n";

/// A `cargo` on `PATH` that makes every Rust source older than the last build before
/// each `cargo test`: cargo then answers every build after the first with the binary it
/// has, as on a filesystem that keeps whole seconds or after the clock was set back.
fn stale_cargo(path: &Path) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;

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
    std::env::join_paths(
        std::iter::once(shim).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap()
}

fn git(path: &Path, args: &[&str]) {
    let run = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&run.stderr)
    );
}

fn run(path: &Path, args: &[&str]) -> (Output, Value, String) {
    let work = path.join("work");
    let run = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(path)
        .args(args)
        .args(["--json", "--work-dir", work.to_str().unwrap()])
        .env("PATH", stale_cargo(path))
        .env("TMT_TEST_REAL_CARGO", env!("CARGO"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr).into_owned();
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    (run, report, stderr)
}

fn assert_cannot_pass(run: &Output, report: &Value, stderr: &str) {
    assert!(
        report["failed_builds"].as_u64().unwrap_or(0) > 0,
        "{report:#}\n{stderr}"
    );
    assert_eq!(
        report["gate"]["reason"], "incomplete_evaluation",
        "{report:#}\n{stderr}"
    );
    assert_eq!(report["evaluation"], "partial", "{report:#}\n{stderr}");
    assert_eq!(run.status.code(), Some(3), "{report:#}\n{stderr}");
}

/// The probes are run and killed; the build of the constant's mutant is answered with
/// the binary of the original. Before, the run passed with `gate.reason` `ok`.
#[test]
fn a_mutant_whose_build_cargo_did_not_redo_keeps_a_rebuild_run_from_passing() {
    let path = package("stopped-builds-mutant");
    let (run, report, stderr) = run(&path, &["--rebuild"]);
    assert!(
        report["mutants_killed"].as_u64().unwrap() > 0,
        "the probes were run: {report:#}\n{stderr}"
    );
    assert!(
        stderr.contains("cargo reused an earlier compilation"),
        "{stderr}"
    );
    assert_cannot_pass(&run, &report, &stderr);
}

/// The same for a change undone under `--since`: the probes of the changed function are
/// run and killed, and the build of the change undone is answered with the binary of
/// the change.
#[test]
fn a_change_undone_whose_build_cargo_did_not_redo_keeps_a_rebuild_run_from_passing() {
    let path = package("stopped-builds-revert");
    let tests = "\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn sign() {\n        assert!(positive(1));\n        assert!(!positive(0));\n        assert!(!positive(-1));\n    }\n}\n";
    write(
        &path,
        "src/lib.rs",
        &format!("pub fn positive(x: i32) -> bool {{ x >= 0 }}\n{tests}"),
    );
    git(&path, &["init", "-q"]);
    git(&path, &["add", "-A"]);
    git(&path, &["commit", "-q", "-m", "base"]);
    write(
        &path,
        "src/lib.rs",
        &format!("pub fn positive(x: i32) -> bool {{ x > 0 }}\n{tests}"),
    );
    let (run, report, stderr) = run(&path, &["--rebuild", "--since", "HEAD"]);
    assert!(
        stderr.contains("the change undone is not evaluated: cargo reused an earlier compilation"),
        "{stderr}"
    );
    assert_cannot_pass(&run, &report, &stderr);
}

/// A mutant that the compiler refuses (`200 * 55` overflows a `u8`) is not a failed
/// build: a run whose other mutants are killed still passes.
#[test]
fn a_mutant_the_compiler_refuses_does_not_keep_a_run_from_passing() {
    let path = package("stopped-builds-refused");
    write(
        &path,
        "src/lib.rs",
        "pub const LIMIT: u8 = 200 + 55;\n\
         #[test] fn limit() { assert_eq!(LIMIT, 255); }\n",
    );
    let work = path.join("work");
    let run = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&path)
        .args(["--rebuild", "--json", "--work-dir", work.to_str().unwrap()])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    let report: Value =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|err| panic!("{err}\n{stderr}"));
    assert!(
        report["unviable_mutants"].as_u64().unwrap() > 0,
        "{report:#}\n{stderr}"
    );
    assert!(
        report.get("failed_builds").is_none(),
        "{report:#}\n{stderr}"
    );
    assert_eq!(report["gate"]["reason"], "ok", "{report:#}\n{stderr}");
    assert_eq!(run.status.code(), Some(0), "{report:#}\n{stderr}");
}
