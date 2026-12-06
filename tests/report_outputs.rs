//! What a run writes and where: every output format on a report at the edge of what JSON
//! numbers hold, the files a run writes at its end, and configuration that names no
//! package.

mod common;

use common::OutputWithinLimit;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_cargo-tmt")
}

fn scratch(label: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tmt-report-outputs-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    // The directory is the project's boundary, whatever lies above the temporary directory.
    fs::canonicalize(&dir).unwrap()
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// A crate named `name` with one function and one test of it.
fn package(dir: &Path, name: &str, lib: &str) {
    write(
        &dir.join("Cargo.toml"),
        &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    );
    write(&dir.join("src/lib.rs"), lib);
}

/// `len < cap` on two `u64`, tested far from the boundary on one side: the gap lets
/// through 2^64 mutants, one more than `u64::MAX`.
const WIDE_GAP: &str = "pub fn fits(len: u64, cap: u64) -> bool {
    len < cap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_or_not() {
        assert!(fits(0, u64::MAX));
        assert!(!fits(5, 3));
    }
}
";

const TWO_POW_64: &str = "18446744073709551616";

fn tmt_in(cwd: &Path, args: &[&str]) -> Output {
    common::fixture_command(bin())
        .current_dir(cwd)
        .args(args)
        .output_within_limit()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn assert_count_fields(finding: &serde_json::Value, number: &str, exact: &str) {
    assert_eq!(finding[number], serde_json::json!(u64::MAX), "{finding:#}");
    assert_eq!(finding[exact], TWO_POW_64, "{finding:#}");
}

#[test]
fn a_gap_wider_than_u64_is_reported_in_every_format() {
    let dir = scratch("wide-gap");
    package(&dir, "fits", WIDE_GAP);
    fs::create_dir_all(dir.join("out")).unwrap();
    let run = |args: &[&str]| {
        let mut all = vec![".", "--quiet", "--work-dir", "work"];
        all.extend_from_slice(args);
        let out = tmt_in(&dir, &all);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?}: stderr: {}",
            text(&out.stderr)
        );
        text(&out.stdout)
    };
    let json = |stdout: &str| -> serde_json::Value {
        serde_json::from_str(stdout).unwrap_or_else(|err| panic!("{err}: {stdout}"))
    };

    // For people: the exact number of the mutants that are not listed.
    for format in ["text", "markdown", "markdown-summary"] {
        let stdout = run(&["--format", format]);
        assert!(
            stdout.contains("more)") && stdout.contains("184467440737095516"),
            "{format}: {stdout}"
        );
    }

    // For programs: a number that stops at u64::MAX and the exact total beside it.
    let single = json(&run(&["--format", "json", "--json-out", "out/single.json"]));
    assert_count_fields(
        &single["findings"][0],
        "survivor_count",
        "survivor_count_exact",
    );
    // `--json-out` holds what `--format json` prints.
    let written = json(&fs::read_to_string(dir.join("out/single.json")).unwrap());
    assert_eq!(written, single);

    let jsonl = run(&["--format", "jsonl", "--json-out", "out/jsonl.json"]);
    let record = json(jsonl.lines().next().unwrap());
    assert_count_fields(
        &record["report"]["findings"][0],
        "survivor_count",
        "survivor_count_exact",
    );
    let written = json(&fs::read_to_string(dir.join("out/jsonl.json")).unwrap());
    assert_count_fields(
        &written["findings"][0],
        "survivor_count",
        "survivor_count_exact",
    );

    let workspace = json(&run(&[
        "--workspace",
        "--format",
        "json",
        "--json-out",
        "out/workspace.json",
    ]));
    assert_count_fields(
        &workspace["packages"][0]["findings"][0],
        "survivor_count",
        "survivor_count_exact",
    );
    let written = json(&fs::read_to_string(dir.join("out/workspace.json")).unwrap());
    assert_eq!(written, workspace);

    for args in [
        &["--format", "sarif"][..],
        &["--workspace", "--format", "sarif"][..],
    ] {
        let sarif = json(&run(args));
        assert_count_fields(
            &sarif["runs"][0]["results"][0]["properties"],
            "survivorCount",
            "survivorCountExact",
        );
    }

    // `explain` reads the exact total back from each of the files.
    for file in ["out/single.json", "out/jsonl.json", "out/workspace.json"] {
        let out = tmt_in(&dir, &["explain", "src/lib.rs:2:5", "--from", file]);
        assert!(out.status.success(), "{file}: {}", text(&out.stderr));
        let stdout = text(&out.stdout);
        assert!(
            stdout.contains(&format!("survivors ({TWO_POW_64} total, showing ")),
            "{file}: {stdout}"
        );
        let out = tmt_in(
            &dir,
            &[
                "explain",
                "src/lib.rs:2:5",
                "--from",
                file,
                "--format",
                "json",
            ],
        );
        assert!(out.status.success(), "{file}: {}", text(&out.stderr));
        assert_count_fields(
            &json(&text(&out.stdout))["findings"][0],
            "survivor_count",
            "survivor_count_exact",
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_package_section_that_names_no_package_stops_the_run() {
    let dir = scratch("package-section");
    package(&dir, "my-crate", WIDE_GAP);
    write(
        &dir.join("tmt.toml"),
        "[package.my_crate]\nrebuild = true\n",
    );
    let out = tmt_in(&dir, &[".", "--quiet", "--work-dir", "work"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("`[package.my_crate]` matches no package")
            && stderr.contains("did you mean `[package.my-crate]`?")
            && stderr.contains("tmt.toml"),
        "stderr: {stderr}"
    );
    assert!(out.stdout.is_empty(), "stdout: {}", text(&out.stdout));
    assert!(!dir.join("work").exists(), "the run had started");

    // Spelt as the package is, the section is applied: with `--list` there is nothing to
    // run, and the configuration is accepted.
    write(
        &dir.join("tmt.toml"),
        "[package.my-crate]\nrebuild = true\n",
    );
    let out = tmt_in(&dir, &[".", "--quiet", "--list", "--work-dir", "work"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", text(&out.stderr));

    // `--no-config` reads no sections at all.
    write(
        &dir.join("tmt.toml"),
        "[package.my_crate]\nrebuild = true\n",
    );
    let out = tmt_in(
        &dir,
        &[
            ".",
            "--quiet",
            "--list",
            "--no-config",
            "--work-dir",
            "work",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}", text(&out.stderr));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_shared_config_above_the_workspace_only_warns_about_other_packages() {
    // A repository of several independent crates with one config at its root.
    let repo = scratch("shared-config");
    fs::create_dir_all(repo.join(".git")).unwrap();
    package(&repo.join("a"), "a", WIDE_GAP);
    write(
        &repo.join("tmt.toml"),
        "[package.a]\njobs = 1\n[package.b]\njobs = 2\n",
    );
    let out = tmt_in(&repo.join("a"), &[".", "--list", "--work-dir", "work"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("tmt: warning:")
            && stderr.contains("`[package.b]` matches no package of this workspace and is ignored"),
        "stderr: {stderr}"
    );
    // A near miss is refused there too.
    write(&repo.join("tmt.toml"), "[package.A]\njobs = 1\n");
    let out = tmt_in(&repo.join("a"), &[".", "--list", "--work-dir", "work"]);
    assert_eq!(out.status.code(), Some(1), "stderr: {}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("did you mean `[package.a]`?"),
        "stderr: {}",
        text(&out.stderr)
    );
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn destinations_are_refused_before_the_campaign_starts() {
    let dir = scratch("destinations-early");
    package(&dir, "fits", WIDE_GAP);
    write(&dir.join("todo.rs"), "// from the run before\n");
    for (args, message) in [
        (
            &["--emit-todos", "todo.rs"][..],
            "refusing to overwrite existing path `todo.rs`",
        ),
        (
            &["--json-out", "missing/out.json"][..],
            "--json-out missing/out.json: directory missing does not exist",
        ),
        (
            &["--emit-todos", "missing/todo.rs", "--format", "jsonl"][..],
            "--emit-todos missing/todo.rs: directory missing does not exist",
        ),
        (
            &["--json-out", "src", "--workspace"][..],
            "--json-out src is a directory",
        ),
    ] {
        let mut all = vec![".", "--quiet", "--work-dir", "work"];
        all.extend_from_slice(args);
        let out = tmt_in(&dir, &all);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: stderr: {stderr}");
        assert!(stderr.contains(message), "{args:?}: stderr: {stderr}");
        assert!(out.stdout.is_empty(), "{args:?}: {}", text(&out.stdout));
        assert!(!dir.join("work").exists(), "{args:?}: the run had started");
    }
    assert_eq!(
        fs::read_to_string(dir.join("todo.rs")).unwrap(),
        "// from the run before\n"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_report_is_printed_when_json_out_cannot_be_written_at_the_end() {
    for workspace in [false, true] {
        let dir = scratch("json-out-late");
        let out_dir = dir.join("reports");
        fs::create_dir_all(&out_dir).unwrap();
        // The directory is there when the run starts; a test of the crate removes it
        // while the campaign runs.
        let lib = WIDE_GAP.replace(
            "assert!(fits(0, u64::MAX));",
            &format!(
                "let _ = std::fs::remove_dir_all({:?});\n        assert!(fits(0, u64::MAX));",
                out_dir.to_str().unwrap()
            ),
        );
        package(&dir, "fits", &lib);
        let mut args = vec![
            ".",
            "--quiet",
            "--work-dir",
            "work",
            "--json-out",
            "reports/out.json",
        ];
        if workspace {
            args.push("--workspace");
        }
        let out = tmt_in(&dir, &args);
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
        assert!(
            stdout.contains("INPUT GAP  src/lib.rs:2:5") && stdout.contains("fits: 4 sites"),
            "workspace {workspace}: the report is missing from stdout: {stdout}\nstderr: {stderr}"
        );
        assert!(
            stderr.contains("tmt: error: writing --json-out reports/out.json"),
            "workspace {workspace}: stderr: {stderr}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_jsonl_failure_is_reported_on_stderr_as_well_as_in_the_record() {
    let dir = scratch("jsonl-error");
    // No manifest: the run fails before it has a report.
    let out = tmt_in(&dir, &[".", "--quiet", "--format", "jsonl"]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    let record: serde_json::Value = serde_json::from_str(stdout.lines().next().unwrap()).unwrap();
    let message = record["error"].as_str().expect("an error record");
    assert!(
        stderr.contains("tmt: error: ") && stderr.contains(message.lines().next().unwrap()),
        "stderr: {stderr}\nrecord: {record}"
    );
    let _ = fs::remove_dir_all(&dir);
}

fn git(dir: &Path, args: &[&str]) {
    let out = common::git_command(dir)
        .args(args)
        .output_within_limit()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
}

/// A tight boundary that every mutant of breaks a test.
const TIGHT: &str = "pub fn limit(n: u32) -> bool {
    n > 3
}

#[cfg(test)]
mod tests {
    #[test]
    fn edges() {
        assert!(super::limit(4));
        assert!(!super::limit(3));
    }
}
";

#[test]
fn a_change_that_was_not_evaluated_keeps_the_run_from_passing() {
    let dir = scratch("unevaluated-change");
    package(&dir, "unevaluated-change", TIGHT);
    write(&dir.join(".gitignore"), "target/\nCargo.lock\nwork/\n");
    // A file of the package that no module declaration leads to.
    write(
        &dir.join("src/stray`x.rs"),
        "pub fn stray() -> u32 {\n    1\n}\n",
    );
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "-A"]);
    git(
        &dir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "base",
        ],
    );
    // Both change: the one that is analysed has every mutant killed and its change
    // undone fails a test; the other is analysed by nothing.
    write(
        &dir.join("src/lib.rs"),
        &TIGHT
            .replace("n > 3", "n > 4")
            .replace("limit(4)", "limit(5)")
            .replace("limit(3)", "limit(4)"),
    );
    write(
        &dir.join("src/stray`x.rs"),
        "pub fn stray() -> u32 {\n    2\n}\n",
    );

    let base = [".", "--quiet", "--work-dir", "work", "--since", "HEAD"];
    let run = |extra: &[&str]| {
        let mut args = base.to_vec();
        args.extend_from_slice(extra);
        let out = tmt_in(&dir, &args);
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        assert_eq!(
            out.status.code(),
            Some(3),
            "{extra:?}: stdout: {stdout}\nstderr: {stderr}"
        );
        stdout
    };

    let single: serde_json::Value = serde_json::from_str(&run(&["--format", "json"])).unwrap();
    assert!(
        single["findings"].as_array().unwrap().is_empty(),
        "{single:#}"
    );
    assert!(single["mutants_killed"].as_u64().unwrap() > 0, "{single:#}");
    assert_eq!(
        single["gate"]["reason"], "unevaluated_changes",
        "{single:#}"
    );
    assert_eq!(single["gate"]["exit_code"], 3, "{single:#}");
    assert_eq!(single["evaluation"], "partial", "{single:#}");

    let stdout = run(&["--format", "text"]);
    assert!(
        stdout.contains("src/stray`x.rs: not evaluated"),
        "text: {stdout}"
    );
    for format in ["markdown", "markdown-summary"] {
        let stdout = run(&["--format", format]);
        assert!(
            stdout.contains("- ``src/stray`x.rs``: not evaluated"),
            "{format}: {stdout}"
        );
    }

    let workspace: serde_json::Value =
        serde_json::from_str(&run(&["--workspace", "--format", "json"])).unwrap();
    assert_eq!(
        workspace["packages"][0]["gate"]["reason"], "unevaluated_changes",
        "{workspace:#}"
    );
    let jsonl = run(&["--workspace", "--format", "jsonl"]);
    let record: serde_json::Value = serde_json::from_str(jsonl.lines().next().unwrap()).unwrap();
    assert_eq!(
        record["report"]["gate"]["reason"], "unevaluated_changes",
        "{record:#}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Whether process `pid` is still there.
#[cfg(unix)]
fn alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[cfg(unix)]
#[test]
fn a_signal_stops_the_package_section_check_and_the_cargo_it_started() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{Duration, Instant};
    for (signal, code) in [("TERM", 143), ("HUP", 129), ("QUIT", 131), ("INT", 130)] {
        let dir = scratch("metadata-signal");
        package(&dir, "my-crate", TIGHT);
        write(
            &dir.join("tmt.toml"),
            "[package.my-crate]\nrebuild = true\n",
        );
        // A `cargo` that never answers, as one stuck on a lock or a network mount.
        let bin_dir = dir.join("bin");
        let pid_file = dir.join("cargo.pid");
        write(
            &bin_dir.join("cargo"),
            &format!(
                "#!/bin/sh\necho $$ > {:?}.tmp && mv {:?}.tmp {:?}\nexec sleep 60\n",
                pid_file, pid_file, pid_file
            ),
        );
        fs::set_permissions(bin_dir.join("cargo"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut child = common::fixture_command(bin())
            .current_dir(&dir)
            .args([".", "--quiet", "--work-dir", "work"])
            .env("PATH", path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !pid_file.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "{signal}: cargo metadata was never started"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let cargo_pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
        let status = std::process::Command::new("kill")
            .args([format!("-{signal}"), child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let signalled = Instant::now();
        let exit = loop {
            if let Some(exit) = child.try_wait().unwrap() {
                break exit;
            }
            if signalled.elapsed() > Duration::from_secs(20) {
                let _ = child.kill();
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", &cargo_pid])
                    .status();
                panic!("{signal}: cargo tmt kept waiting for cargo metadata");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(exit.code(), Some(code), "{signal}");
        // The `cargo` it started was stopped with it, not left behind.
        let gone = Instant::now();
        while alive(&cargo_pid) {
            if gone.elapsed() > Duration::from_secs(10) {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", &cargo_pid])
                    .status();
                panic!("{signal}: cargo metadata ({cargo_pid}) was left running");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!dir.join("work").exists(), "{signal}: the run had started");
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Runs `cargo-tmt` in `cwd` and gives up after `limit`: a FIFO opened without
/// `O_NONBLOCK` would block the run for good.
#[cfg(unix)]
fn tmt_in_within(cwd: &Path, args: &[&str], limit: std::time::Duration) -> Output {
    let mut child = common::fixture_command(bin())
        .current_dir(cwd)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("cargo-tmt {args:?} did not finish within {limit:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

#[cfg(unix)]
#[test]
fn a_fifo_in_place_of_the_config_file_is_refused_without_blocking() {
    let dir = scratch("fifo-config");
    package(&dir, "fits", WIDE_GAP);
    let fifo = dir.join("tmt.toml");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    for args in [
        &[".", "--quiet", "--list"][..],
        &[".", "--quiet", "--list", "--config", "tmt.toml"][..],
    ] {
        let out = tmt_in_within(&dir, args, std::time::Duration::from_secs(60));
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: stderr: {stderr}");
        assert!(
            stderr.contains("not a regular file"),
            "{args:?}: stderr: {stderr}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

/// The report, the todo stubs and the baselines are different files: a report written
/// over the baseline would cost the next run its suppressions. Refused before the
/// campaign starts, wherever the baseline is named; a baseline that is also the
/// `--write-baseline` file is how it is updated, and is not refused.
#[test]
fn a_report_or_stubs_that_would_overwrite_a_baseline_are_refused_before_the_run() {
    let dir = scratch("overlapping-files");
    package(&dir, "fits", WIDE_GAP);
    let cases: [(&str, &[&str], &str); 5] = [
        (
            "",
            &["--json-out", "base.json", "--write-baseline", "./base.json"],
            "--json-out and --write-baseline name the same file `base.json`",
        ),
        (
            "",
            &["--emit-todos", "todo.rs", "--write-baseline", "todo.rs"],
            "--emit-todos and --write-baseline name the same file `todo.rs`",
        ),
        (
            "",
            &["--json-out", "base.json", "--baseline", "base.json"],
            "--json-out and --baseline name the same file",
        ),
        (
            "baseline = \"base.json\"\n",
            &["--json-out", "sub/../base.json"],
            "--json-out and the `baseline` of the config file name the same file",
        ),
        (
            "[package.fits]\nbaseline = \"base.json\"\n",
            &["--workspace", "--json-out", "base.json"],
            "--json-out and the `baseline` of `[package.fits]` name the same file",
        ),
    ];
    fs::create_dir_all(dir.join("sub")).unwrap();
    for (config, args, message) in cases {
        let _ = fs::remove_file(dir.join("tmt.toml"));
        if !config.is_empty() {
            write(&dir.join("tmt.toml"), config);
        }
        write(&dir.join("base.json"), "{\"kept\": true}\n");
        let mut all = vec![".", "--quiet", "--work-dir", "work"];
        all.extend_from_slice(args);
        let out = tmt_in(&dir, &all);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: stderr: {stderr}");
        assert!(stderr.contains(message), "{args:?}: stderr: {stderr}");
        assert!(out.stdout.is_empty(), "{args:?}: {}", text(&out.stdout));
        assert!(!dir.join("work").exists(), "{args:?}: the run had started");
        assert_eq!(
            fs::read_to_string(dir.join("base.json")).unwrap(),
            "{\"kept\": true}\n",
            "{args:?}"
        );
        assert!(!dir.join("todo.rs").exists(), "{args:?}");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// A run that fails writes no todo stubs and says why, on every output path: "no
/// findings" would claim a result the run does not have.
#[test]
fn a_failed_run_skips_the_todo_stubs_and_says_why_on_every_output_path() {
    for args in [
        &[][..],
        &["--format", "json"][..],
        &["--format", "jsonl"][..],
        &["--workspace"][..],
        &["--workspace", "--format", "jsonl"][..],
    ] {
        // No manifest: the run fails before it has a report.
        let dir = scratch("failed-todos");
        let mut all = vec![".", "--quiet", "--emit-todos", "todo.rs"];
        all.extend_from_slice(args);
        let out = tmt_in(&dir, &all);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: stderr: {stderr}");
        assert!(
            stderr.contains("tmt: the run failed; skipped writing todo.rs"),
            "{args:?}: stderr: {stderr}"
        );
        assert!(
            !stderr.contains("no findings"),
            "{args:?}: stderr: {stderr}"
        );
        assert!(!dir.join("todo.rs").exists(), "{args:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Only the members a workspace run analyses count: a baseline of a member left out of
/// the `-p` list, or a top-level baseline that every selected member overrides, is not one the
/// run uses.
#[test]
fn only_the_baselines_of_the_members_that_run_are_compared() {
    let dir = scratch("overlap-members");
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\", \"c\"]\nresolver = \"2\"\n",
    );
    for name in ["a", "b", "c"] {
        package(&dir.join(name), name, "pub fn nothing() {}\n");
    }
    write(
        &dir.join("tmt.toml"),
        "baseline = \"top.json\"\n[package.a]\nbaseline = \"a.json\"\n[package.b]\nbaseline = \"b.json\"\n",
    );
    for (args, refused_by) in [
        (&["-p", "a", "-p", "c", "--json-out", "b.json"][..], None),
        (&["-p", "a", "-p", "b", "--json-out", "top.json"][..], None),
        (
            &["-p", "a", "-p", "b", "--json-out", "b.json"][..],
            Some("the `baseline` of `[package.b]`"),
        ),
        (
            &["-p", "a", "-p", "c", "--json-out", "top.json"][..],
            Some("the `baseline` of the config file"),
        ),
        (
            &["--workspace", "--json-out", "a.json"][..],
            Some("the `baseline` of `[package.a]`"),
        ),
    ] {
        let mut all = vec![".", "--quiet", "--work-dir", "work"];
        all.extend_from_slice(args);
        let out = tmt_in(&dir, &all);
        let stderr = text(&out.stderr);
        match refused_by {
            Some(label) => {
                assert_eq!(out.status.code(), Some(1), "{args:?}: stderr: {stderr}");
                assert!(
                    stderr.contains(&format!("--json-out and {label} name the same file")),
                    "{args:?}: stderr: {stderr}"
                );
            }
            None => assert!(
                !stderr.contains("name the same file"),
                "{args:?}: stderr: {stderr}"
            ),
        }
        let _ = fs::remove_dir_all(dir.join("work"));
    }
    let _ = fs::remove_dir_all(&dir);
}

/// Updating a baseline in place (`--baseline X --write-baseline X`) is how a baseline is
/// kept, and a baseline that tmt.toml names is taken from the config file's directory,
/// not from where the command runs.
#[test]
fn a_baseline_is_updated_in_place_and_compared_where_the_config_puts_it() {
    let dir = scratch("overlap-in-place");
    package(&dir, "fits", WIDE_GAP);
    let first = tmt_in(
        &dir,
        &[
            ".",
            "--quiet",
            "--work-dir",
            "work",
            "--write-baseline",
            "base.json",
        ],
    );
    assert_eq!(first.status.code(), Some(2), "{}", text(&first.stderr));
    let update = tmt_in(
        &dir,
        &[
            ".",
            "--quiet",
            "--work-dir",
            "work",
            "--baseline",
            "base.json",
            "--write-baseline",
            "base.json",
        ],
    );
    assert_eq!(update.status.code(), Some(0), "{}", text(&update.stderr));
    assert!(dir.join("base.json").is_file());

    write(&dir.join("conf/tmt.toml"), "baseline = \"base.json\"\n");
    let refused = tmt_in(
        &dir,
        &[
            ".",
            "--quiet",
            "--work-dir",
            "work",
            "--config",
            "conf/tmt.toml",
            "--json-out",
            "conf/base.json",
        ],
    );
    let stderr = text(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("--json-out and the `baseline` of the config file name the same file"),
        "stderr: {stderr}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A workspace run in which one member fails writes no stubs, not even those of the
/// members that completed: the stub file is never overwritten, so a partial one would
/// make the same command refuse to start once the failing member is fixed. The report
/// still carries the completed member's findings.
#[test]
fn a_workspace_run_with_a_failed_member_writes_no_todo_stubs() {
    let dir = scratch("failed-member-todos");
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
    );
    package(&dir.join("a"), "a", WIDE_GAP);
    // The baseline tests of `b` fail, so `b` has no result.
    package(
        &dir.join("b"),
        "b",
        "pub fn one() -> u32 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn broken() {\n        assert_eq!(super::one(), 2);\n    }\n}\n",
    );
    for format in ["json", "jsonl"] {
        let out = tmt_in(
            &dir,
            &[
                ".",
                "--quiet",
                "--workspace",
                "--work-dir",
                "work",
                "--format",
                format,
                "--emit-todos",
                "todo.rs",
            ],
        );
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        assert_eq!(
            out.status.code(),
            Some(1),
            "{format}: stdout: {stdout}\nstderr: {stderr}"
        );
        let documents: Vec<serde_json::Value> = match format {
            "json" => vec![serde_json::from_str(&stdout).unwrap()],
            _ => stdout
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect(),
        };
        assert!(
            documents
                .iter()
                .any(|document| has_findings_of(document, "a")),
            "{format}: the completed member's findings are reported: {stdout}"
        );
        assert!(
            stderr.contains("tmt: the run failed; skipped writing todo.rs"),
            "{format}: stderr: {stderr}"
        );
        assert!(!dir.join("todo.rs").exists(), "{format}");
        let _ = fs::remove_dir_all(dir.join("work"));
    }
    let _ = fs::remove_dir_all(&dir);
}

/// Whether `value` holds, at any depth, the report of `package` with a finding.
fn has_findings_of(value: &serde_json::Value, package: &str) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            (map.get("package").and_then(|name| name.as_str()) == Some(package)
                && map
                    .get("findings")
                    .and_then(|findings| findings.as_array())
                    .is_some_and(|findings| !findings.is_empty()))
                || map.values().any(|child| has_findings_of(child, package))
        }
        serde_json::Value::Array(items) => items.iter().any(|item| has_findings_of(item, package)),
        _ => false,
    }
}
