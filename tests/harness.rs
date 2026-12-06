//! The test harness itself: the git the tests run touches only the repositories the tests
//! make (tests/data/git_isolation.pict), a process a test waits on cannot hold it forever,
//! `formal/check.sh` reports every PICT model that fails, and the tests the CI workflow
//! names exist.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{OutputWithinLimit, git_command, output_within};

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("harness")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Runs git as a test does, in `dir`; `plain` is git as the tests ran it before
/// `git_command`: told where to work and who commits, nothing else.
fn git(dir: &Path, plain: bool, args: &[&str]) -> String {
    let mut command = if plain {
        let mut command = Command::new("git");
        command.arg("-C").arg(dir).args([
            "-c",
            "user.name=tmt-test",
            "-c",
            "user.email=tmt-test@example.com",
        ]);
        command
    } else {
        git_command(dir)
    };
    let out = command.args(args).output_within_limit().unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        text(&out.stderr)
    );
    text(&out.stdout).trim().to_string()
}

/// Not a test of its own: the body of `a_test_git_command_leaves_the_repository_outside_alone`,
/// run in a child process whose environment that test sets. Does nothing when run on its own.
#[test]
fn git_isolation_probe() {
    let Some(operation) = std::env::var_os("TMT_HARNESS_GIT_PROBE") else {
        return;
    };
    let operation = operation.into_string().unwrap();
    let repo = PathBuf::from(std::env::var_os("TMT_HARNESS_GIT_PROBE_REPO").unwrap());
    let plain = std::env::var_os("TMT_HARNESS_GIT_PROBE_PLAIN").is_some();
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("inner.txt"), "inner\n").unwrap();
    git(&repo, plain, &["init", "-q"]);
    if let Some(config) = std::env::var_os("TMT_HARNESS_GIT_PROBE_CONFIG") {
        let mut local = fs::read_to_string(repo.join(".git/config")).unwrap();
        local.push_str(&fs::read_to_string(config).unwrap());
        fs::write(repo.join(".git/config"), local).unwrap();
    }
    git(&repo, plain, &["add", "inner.txt"]);
    assert_eq!(git(&repo, plain, &["ls-files"]), "inner.txt");
    match operation.as_str() {
        "stage" => {
            git(&repo, plain, &["write-tree"]);
        }
        "commit" | "tag" => {
            git(&repo, plain, &["commit", "-q", "-m", "inner"]);
            let commit = git(&repo, plain, &["cat-file", "commit", "HEAD"]);
            assert!(!commit.contains("gpgsig"), "{commit}");
            assert_eq!(
                git(&repo, plain, &["ls-tree", "--name-only", "HEAD"]),
                "inner.txt"
            );
            if operation == "tag" {
                git(&repo, plain, &["tag", "-a", "-m", "inner", "v1"]);
                let tag = git(&repo, plain, &["cat-file", "tag", "v1"]);
                assert!(!tag.contains("BEGIN"), "{tag}");
            }
        }
        other => panic!("no operation {other}"),
    }
}

/// Every file under `dir` with its contents.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    files
}

/// The environment of one row of tests/data/git_isolation.pict.tsv, as a hook or a
/// wrapper could leave it to `cargo test`. Signing goes through `gpg.program=false`, so
/// that a commit or a tag that tries to sign fails; only the operation of the row is
/// signed, so that the control run of a tag gets as far as the tag.
fn outer_environment(
    outer: &Path,
    config: &Path,
    redirect: &str,
    signing: &str,
    operation: &str,
) -> Vec<(String, String)> {
    let git_dir = outer.join(".git");
    let path = |p: &Path| p.to_str().unwrap().to_string();
    let mut env = Vec::new();
    match redirect {
        "none" => {}
        "GIT_DIR" | "GIT_COMMON_DIR" => env.push((redirect.to_string(), path(&git_dir))),
        "GIT_WORK_TREE" => env.push((redirect.to_string(), path(outer))),
        "GIT_INDEX_FILE" => env.push((redirect.to_string(), path(&git_dir.join("index")))),
        "GIT_OBJECT_DIRECTORY" => env.push((redirect.to_string(), path(&git_dir.join("objects")))),
        other => panic!("no redirect {other}"),
    }
    let signed: &[&str] = match operation {
        "commit" => &["commit"],
        "tag" => &["tag"],
        _ => &["commit", "tag"],
    };
    let mut settings: Vec<(String, &str)> = signed
        .iter()
        .map(|section| (format!("{section}.gpgsign"), "true"))
        .collect();
    settings.push(("gpg.program".into(), "false"));
    let mut file = String::new();
    for (key, value) in &settings {
        let (section, name) = key.split_once('.').unwrap();
        file.push_str(&format!("[{section}]\n\t{name} = {value}\n"));
    }
    fs::write(config, &file).unwrap();
    let empty = config.with_extension("empty");
    fs::write(&empty, "").unwrap();
    // Without signing, the user's own configuration stays out too, so that the plain
    // control run below signs nothing with a real key.
    let global = if signing == "global" { config } else { &empty };
    env.push(("GIT_CONFIG_GLOBAL".into(), path(global)));
    match signing {
        "none" | "global" => {}
        "system" => env.push(("GIT_CONFIG_SYSTEM".into(), path(config))),
        // `git init` copies the template's configuration into the new repository.
        "template" => {
            let template = config.with_extension("template");
            fs::create_dir_all(&template).unwrap();
            fs::write(template.join("config"), &file).unwrap();
            // A template brings hooks along too: this one refuses every commit. Not for a
            // tag, whose control run has to get past its commit to the tag.
            fs::create_dir_all(template.join("hooks")).unwrap();
            fs::write(template.join("hooks/pre-commit"), "#!/bin/sh\nexit 1\n").unwrap();
            if operation == "tag" {
                fs::remove_file(template.join("hooks/pre-commit")).unwrap();
            }
            #[cfg(unix)]
            if operation != "tag" {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(
                    template.join("hooks/pre-commit"),
                    fs::Permissions::from_mode(0o755),
                )
                .unwrap();
            }
            env.push(("GIT_TEMPLATE_DIR".into(), path(&template)));
        }
        // The test's own repository asks for signing (the probe copies the file into its
        // configuration): only the settings `git_command` passes keep it from signing.
        "repository" => env.push(("TMT_HARNESS_GIT_PROBE_CONFIG".into(), path(config))),
        "parameters" => env.push((
            "GIT_CONFIG_PARAMETERS".into(),
            settings
                .iter()
                .map(|(key, value)| format!("'{key}'='{value}'"))
                .collect::<Vec<_>>()
                .join(" "),
        )),
        "count" => {
            env.push(("GIT_CONFIG_COUNT".into(), settings.len().to_string()));
            for (i, (key, value)) in settings.iter().enumerate() {
                env.push((format!("GIT_CONFIG_KEY_{i}"), key.to_string()));
                env.push((format!("GIT_CONFIG_VALUE_{i}"), value.to_string()));
            }
        }
        other => panic!("no signing {other}"),
    }
    env
}

/// Runs `git_isolation_probe` in a child test process with only `env` of git's variables:
/// none of the environment `cargo test` was started in, so that the control run cannot
/// reach a real repository.
fn probe(dir: &Path, operation: &str, plain: bool, env: &[(String, String)]) -> (bool, String) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(|name| name.starts_with("GIT_")) {
            command.env_remove(name);
        }
    }
    command
        .args([
            "--exact",
            "git_isolation_probe",
            "--test-threads=1",
            "--nocapture",
        ])
        .env("TMT_HARNESS_GIT_PROBE", operation)
        .env("TMT_HARNESS_GIT_PROBE_REPO", dir.join("inner"));
    if plain {
        command.env("TMT_HARNESS_GIT_PROBE_PLAIN", "1");
    }
    for (name, value) in env {
        command.env(name, value);
    }
    let out = command.output_within_limit().unwrap();
    let said = format!("{}\n{}", text(&out.stdout), text(&out.stderr));
    let ran = said.contains("test result: ok. 1 passed");
    (out.status.success() && ran, said)
}

/// Whatever a hook or a wrapper exported (a `GIT_DIR` of the repository the tests are run
/// from, signing by default), a test's git works on the repository the test made, signs
/// nothing, and leaves every other repository as it was. The same run with git called as
/// the tests used to call it shows that each environment would have done harm.
#[test]
fn a_test_git_command_leaves_the_repository_outside_alone() {
    let table = include_str!("data/git_isolation.pict.tsv");
    let mut rows = table.lines();
    assert_eq!(rows.next(), Some("Redirect\tSigning\tOperation"));
    let mut checked = 0;
    for (n, row) in rows.enumerate() {
        let cells: Vec<&str> = row.split('\t').collect();
        let [redirect, signing, operation] = cells[..] else {
            panic!("row {row:?}");
        };
        for plain in [false, true] {
            let dir = scratch(&format!("git-isolation-{n}-{plain}"));
            let outer = dir.join("outer");
            fs::create_dir_all(&outer).unwrap();
            fs::write(outer.join("outer.txt"), "outer\n").unwrap();
            git(&outer, false, &["init", "-q"]);
            git(&outer, false, &["add", "outer.txt"]);
            git(&outer, false, &["commit", "-q", "-m", "outer"]);
            let before = snapshot(&outer);
            let env = outer_environment(
                &outer,
                &dir.join("signing.gitconfig"),
                redirect,
                signing,
                operation,
            );
            let (passed, said) = probe(&dir, operation, plain, &env);
            let unchanged = snapshot(&outer) == before;
            let case = format!("{redirect} {signing} {operation} plain={plain}");
            if plain {
                // Signing does not come into staging.
                let harmful = redirect != "none" || (signing != "none" && operation != "stage");
                if harmful {
                    assert!(!(passed && unchanged), "{case}: did no harm\n{said}");
                }
            } else {
                assert!(passed, "{case}\n{said}");
                assert!(unchanged, "{case}: the repository outside changed\n{said}");
            }
            let _ = fs::remove_dir_all(&dir);
        }
        checked += 1;
    }
    assert!(checked >= 30, "{checked} rows");
}

/// Waiting on a process is bounded: past the limit it is stopped, and the test fails with
/// what it wrote.
#[cfg(unix)]
mod waiting {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    fn panic_text(result: std::thread::Result<impl Sized>) -> String {
        let Err(payload) = result else {
            panic!("did not fail")
        };
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap()
    }

    #[test]
    fn a_process_that_ends_in_time_gives_its_status_and_output() {
        let out = output_within(
            &mut sh("echo out; echo err >&2; exit 3"),
            Duration::from_secs(60),
        )
        .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(text(&out.stdout), "out\n");
        assert_eq!(text(&out.stderr), "err\n");
    }

    #[test]
    fn a_process_still_running_at_the_limit_is_stopped_and_its_output_shown() {
        let started = Instant::now();
        let failed = catch_unwind(AssertUnwindSafe(|| {
            output_within(
                &mut sh("echo started; echo trouble >&2; exec sleep 60"),
                Duration::from_secs(1),
            )
        }));
        let message = panic_text(failed);
        assert!(message.contains("still running after 1s"), "{message}");
        assert!(message.contains("started"), "{message}");
        assert!(message.contains("trouble"), "{message}");
        assert!(started.elapsed() < Duration::from_secs(8), "{message}");
    }

    #[test]
    fn a_process_that_ignores_sigterm_is_killed() {
        let started = Instant::now();
        let failed = catch_unwind(AssertUnwindSafe(|| {
            output_within(
                &mut sh("trap '' TERM; echo started; exec sleep 120"),
                Duration::from_secs(1),
            )
        }));
        let message = panic_text(failed);
        assert!(message.contains("still running after 1s"), "{message}");
        assert!(message.contains("started"), "{message}");
        assert!(message.contains("signal: 9"), "{message}");
        assert!(started.elapsed() < Duration::from_secs(30), "{message}");
    }

    /// Whether the process `pid` is gone, waiting for it a little: a process killed by
    /// the helper is reaped by its new parent.
    /// A zombie, waiting for a parent that does not reap it, counts as gone.
    fn gone(pid: &str) -> bool {
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(10) {
            let state = Command::new("ps")
                .args(["-o", "stat=", "-p", pid])
                .output()
                .unwrap();
            let state = text(&state.stdout);
            if state.trim().is_empty() || state.trim_start().starts_with('Z') {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// A process the child left behind, holding its output open, is killed with the rest.
    #[test]
    fn output_held_open_by_a_process_left_behind_fails_at_the_limit() {
        let dir = scratch("held-open");
        let pid_file = dir.join("pid");
        // The child lives long enough to be looked at, then leaves `sleep` behind.
        let script = format!(
            "sleep 60 & echo $! > '{}'; echo done; sleep 2",
            pid_file.to_str().unwrap()
        );
        let started = Instant::now();
        let failed = catch_unwind(AssertUnwindSafe(|| {
            output_within(&mut sh(&script), Duration::from_secs(4))
        }));
        let pid = fs::read_to_string(&pid_file).unwrap();
        let left = gone(pid.trim());
        if !left {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
        let message = panic_text(failed);
        assert!(message.contains("output was still held open"), "{message}");
        assert!(message.contains("done"), "{message}");
        assert!(left, "process {} left running", pid.trim());
        assert!(started.elapsed() < Duration::from_secs(15), "{message}");
    }

    /// What a child still running at the limit started is killed too, and what the child
    /// wrote as it was stopped is in the message.
    #[test]
    fn what_a_stopped_process_started_is_killed_too() {
        let dir = scratch("stopped-with-children");
        let pid_file = dir.join("pid");
        let script = format!(
            "trap 'echo last words >&2; exit 1' TERM; sleep 60 & echo $! > '{}'; echo started; wait",
            pid_file.to_str().unwrap()
        );
        let failed = catch_unwind(AssertUnwindSafe(|| {
            output_within(&mut sh(&script), Duration::from_secs(2))
        }));
        let pid = fs::read_to_string(&pid_file).unwrap();
        let left = gone(pid.trim());
        if !left {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
        let message = panic_text(failed);
        assert!(message.contains("still running after 2s"), "{message}");
        assert!(message.contains("started"), "{message}");
        assert!(message.contains("last words"), "{message}");
        assert!(left, "process {} left running", pid.trim());
    }

    /// A process started after the helper first looked, under one it had already seen, is
    /// killed too.
    #[test]
    fn what_is_started_after_the_first_look_is_killed_too() {
        let dir = scratch("started-later");
        let pid_file = dir.join("pid");
        let script = format!(
            "( sleep 1; sleep 60 & echo $! > '{}'; wait ) & echo started; wait",
            pid_file.to_str().unwrap()
        );
        let failed = catch_unwind(AssertUnwindSafe(|| {
            output_within(&mut sh(&script), Duration::from_secs(3))
        }));
        let pid = fs::read_to_string(&pid_file).unwrap();
        let left = gone(pid.trim());
        if !left {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
        let message = panic_text(failed);
        assert!(message.contains("still running after 3s"), "{message}");
        assert!(left, "process {} left running", pid.trim());
    }

    /// The watchdog kills a process still there at its limit, and does nothing once it is
    /// dropped.
    #[test]
    fn a_watchdog_kills_at_its_limit_and_not_after_it_is_dropped() {
        let dir = scratch("watchdog");
        let pid_file = dir.join("pid");
        let script = format!(
            "sleep 60 & echo $! > '{}'; wait",
            pid_file.to_str().unwrap()
        );
        let mut slow = sh(&script).spawn().unwrap();
        let _watchdog = common::Watchdog::start(slow.id(), Duration::from_secs(2));
        let began = Instant::now();
        let status = slow.wait().unwrap();
        assert!(began.elapsed() < Duration::from_secs(10));
        assert!(!status.success());
        let pid = fs::read_to_string(&pid_file).unwrap();
        let left = gone(pid.trim());
        if !left {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
        assert!(left, "process {} left running", pid.trim());

        let mut quick = sh("sleep 2").spawn().unwrap();
        drop(common::Watchdog::start(quick.id(), Duration::from_secs(1)));
        assert!(quick.wait().unwrap().success());
    }
}

/// Not a test of its own: run by `a_fixture_does_not_inherit_what_points_git_elsewhere` in
/// a child process with git's variables set.
#[test]
fn fixture_environment_probe() {
    if std::env::var_os("TMT_HARNESS_FIXTURE_PROBE").is_none() {
        return;
    }
    let out = common::fixture_command("env")
        .output_within_limit()
        .unwrap();
    let env = text(&out.stdout);
    for name in common::GIT_ENVIRONMENT {
        assert!(
            !env.lines()
                .any(|line| line.starts_with(&format!("{name}="))),
            "{name} reached the fixture:\n{env}"
        );
    }
    assert!(env.contains("TMT_HARNESS_FIXTURE_PROBE=1"), "{env}");
}

/// A fixture's own tests may run git (one commits meanwhile, one reads the index): what
/// `cargo test` inherited from a hook must not point them at the repository outside.
#[cfg(unix)]
#[test]
fn a_fixture_does_not_inherit_what_points_git_elsewhere() {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "fixture_environment_probe", "--nocapture"])
        .env("TMT_HARNESS_FIXTURE_PROBE", "1");
    for name in common::GIT_ENVIRONMENT {
        command.env(name, "/nonexistent/outer");
    }
    let out = command.output_within_limit().unwrap();
    let said = format!("{}\n{}", text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "{said}");
    assert!(said.contains("test result: ok. 1 passed"), "{said}");
}

/// Lays out a copy of `formal/check.sh` with one TLA+ model, one Lean file and the PICT
/// models given, and stub `java`, `elan` and `pict` commands: the stub `pict` fails, with
/// a message, for a model whose name starts with `broken`, and prints the table under
/// tests/data otherwise.
#[cfg(unix)]
fn formal_tree(name: &str, models: &[&str]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch(name);
    let repo = dir.join("repo");
    for sub in ["formal/tla", "formal/lean", "formal/pict", "tests/data"] {
        fs::create_dir_all(repo.join(sub)).unwrap();
    }
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("formal/check.sh"),
        repo.join("formal/check.sh"),
    )
    .unwrap();
    fs::write(repo.join("formal/tla/M.tla"), "---- MODULE M ----\n====\n").unwrap();
    fs::write(repo.join("formal/tla/M.cfg"), "INVARIANT Inv\n").unwrap();
    fs::write(
        repo.join("formal/lean/P.lean"),
        "theorem t : True := trivial\n",
    )
    .unwrap();
    let mut readme = String::new();
    for model in models {
        fs::write(repo.join(format!("formal/pict/{model}.pict")), "A: 1, 2\n").unwrap();
        fs::write(
            repo.join(format!("tests/data/{model}.pict.tsv")),
            "A\n1\n2\n",
        )
        .unwrap();
        readme.push_str(&format!("| `{model}.pict` | 2-way | x |\n"));
    }
    fs::write(repo.join("formal/README.md"), readme).unwrap();
    // A pairwise model kept beside its table.
    fs::write(repo.join("tests/data/side.pict"), "A: 1, 2\n").unwrap();
    fs::write(repo.join("tests/data/side.pict.tsv"), "A\n1\n2\n").unwrap();
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let stubs = [
        (
            "java",
            "#!/bin/sh\necho 'Model checking completed. No error has been found.'\necho '1 states generated, 1 distinct states found, 0 states left on queue.'\n",
        ),
        ("elan", "#!/bin/sh\nexit 0\n"),
        (
            "pict",
            "#!/bin/sh\ncase \"$(basename \"$1\")\" in\n  broken*) echo \"Input Error: cannot parse $(basename \"$1\")\" >&2; exit 2;;\nesac\nm=\"$(basename \"$1\" .pict)\"\nif [ -f \"tests/data/$m.pict.tsv\" ]; then cat \"tests/data/$m.pict.tsv\"; else cat \"tests/data/$m.tsv\"; fi\n",
        ),
    ];
    for (stub, body) in stubs {
        fs::write(bin.join(stub), body).unwrap();
        fs::set_permissions(bin.join(stub), fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(dir.join("tla2tools.jar"), "").unwrap();
    dir
}

#[cfg(unix)]
fn check_formal(dir: &Path) -> (Option<i32>, String, String) {
    let path = std::env::join_paths(
        std::iter::once(dir.join("bin"))
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let out = Command::new("bash")
        .arg(dir.join("repo/formal/check.sh"))
        .env("PATH", path)
        .env("TLA_JAR", dir.join("tla2tools.jar"))
        .output_within_limit()
        .unwrap();
    (out.status.code(), text(&out.stdout), text(&out.stderr))
}

/// A PICT model that pict cannot read is named, with pict's own message, the models after
/// it are still checked, and the script fails at the end.
#[cfg(unix)]
#[test]
fn check_sh_reports_a_failing_pict_model_and_checks_the_rest() {
    let dir = formal_tree("check-broken", &["alpha", "broken", "omega"]);
    let (code, stdout, stderr) = check_formal(&dir);
    let said = format!("{stdout}\n{stderr}");
    assert_eq!(code, Some(1), "{said}");
    assert!(stderr.contains("PICT broken.pict: FAILED"), "{said}");
    assert!(
        stderr.contains("Input Error: cannot parse broken.pict"),
        "{said}"
    );
    assert!(stdout.contains("PICT alpha.pict: ok"), "{said}");
    assert!(stdout.contains("PICT omega.pict: ok"), "{said}");
    assert!(stderr.contains("formal checks failed"), "{said}");
    let _ = fs::remove_dir_all(&dir);
}

/// The same layout with no broken model passes: the stubs stand in for the tools.
#[cfg(unix)]
#[test]
fn check_sh_passes_when_every_model_does() {
    let dir = formal_tree("check-good", &["alpha", "omega"]);
    let (code, stdout, stderr) = check_formal(&dir);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("formal checks passed"),
        "{stdout}\n{stderr}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A test that a CI step names with `--exact` exists in the test target the step names:
/// renamed, the step would run no test and pass.
#[test]
fn the_tests_the_ci_workflow_names_exist() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow = fs::read_to_string(root.join(".github/workflows/ci.yml")).unwrap();
    let mut named = 0;
    for line in workflow.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let after = |flag: &str| {
            words
                .iter()
                .position(|w| *w == flag)
                .and_then(|i| words.get(i + 1))
                .copied()
        };
        let (Some(target), Some(name)) = (after("--test"), after("--exact")) else {
            continue;
        };
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let source = fs::read_to_string(root.join(format!("tests/{target}.rs")))
            .unwrap_or_else(|err| panic!("{line}: no tests/{target}.rs: {err}"));
        assert!(
            source.contains(&format!("fn {name}(")),
            "{line}: no test {name} in tests/{target}.rs"
        );
        named += 1;
    }
    assert!(named > 0, "no step of ci.yml names a test with --exact");
}

/// Every git command a test runs goes through `common::git_command`. Git started by the
/// code of a fixture (inside a string) and the control run of this file are not the tests'
/// own.
#[test]
fn the_tests_run_git_only_through_git_command() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut offenders = Vec::new();
    for entry in fs::read_dir(&tests).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        if !name.ends_with(".rs") || name == "harness.rs" {
            continue;
        }
        let source = fs::read_to_string(&path).unwrap();
        let mut in_raw_string = false;
        for (n, line) in source.lines().enumerate() {
            // A fixture's source is a raw string: `r#"` opens it and `"#` closes it.
            let opens = line.matches("r#\"").count();
            let closes = line.matches("\"#").count();
            if !in_raw_string && line.contains("Command::new(\"git\")") {
                offenders.push(format!("{name}:{}: {}", n + 1, line.trim()));
            }
            if opens > closes {
                in_raw_string = true;
            } else if closes > opens {
                in_raw_string = false;
            }
        }
    }
    assert!(offenders.is_empty(), "{}", offenders.join("\n"));
}
