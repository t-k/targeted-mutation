//! Integration tests for cross-checked review findings (A, E, F, L).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;

fn temp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ts-review-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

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

#[test]
fn tracked_src_node_modules_module_is_copied_and_mutated() {
    let dir = temp_dir("tracked-node-modules");
    fs::create_dir_all(dir.join("src/node_modules")).unwrap();
    fs::create_dir_all(dir.join("web/node_modules")).unwrap();
    fs::write(dir.join("web/package.json"), "{}\n").unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"nm-mod\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "pub mod node_modules {\n    pub mod rules;\n}\n#[path = \"../web/node_modules/web_rules.rs\"]\npub mod web_rules;\n",
    )
    .unwrap();
    fs::write(
        dir.join("web/node_modules/web_rules.rs"),
        "pub fn flag(x: i32) -> bool { x > 5 }\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/node_modules/rules.rs"),
        r#"
pub fn eligible(x: i32) -> bool {
    x > 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_positive_only() {
        assert!(eligible(20));
        assert!(!eligible(0));
    }
}
"#,
    )
    .unwrap();

    // Initialize git repo and track `src/node_modules/rules.rs`.
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "tmt@example.com"],
        &["config", "user.name", "tmt"],
        &["add", "."],
        &["commit", "-q", "--no-gpg-sign", "-m", "init"],
    ] {
        let out = common::git_command(&dir)
            .args(args)
            .output_within_limit()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed: {out:?}");
    }

    let (code, stdout, stderr) = tmt(
        &dir,
        &["--lines", "src/node_modules/rules.rs", "--format", "json"],
    );
    assert_eq!(
        code, 2,
        "expected gap in tracked src/node_modules/rules.rs\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let rep: Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        rep["sites"].as_u64().unwrap() > 0,
        "expected sites > 0, got {rep}"
    );
    assert!(
        rep["mutants_run"].as_u64().unwrap() > 0,
        "expected mutants_run > 0, got {rep}"
    );
}

#[cfg(unix)]
#[test]
fn single_sigint_during_wrapper_grace_stops_promptly_with_partial_report() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = temp_dir("sigint-wrapper-grace");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"grace-int\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        r#"
pub fn f(x: i32) -> i32 {
    if x > 0 { x + 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t() {
        assert_eq!(f(1), 2);
        assert_eq!(f(0), 0);
    }
}
"#,
    )
    .unwrap();

    let marker = dir.join("in-grace.marker");
    let wrapper = dir.join("ignore-term-wrapper.sh");
    // On baseline (no TMT_MUTANT), run normally. On mutant, trap SIGTERM, write
    // the marker file when SIGTERM arrives (entering wrapper_grace), and sleep 60s.
    let script = format!(
        "#!/bin/sh\n\
         if [ -z \"${{TMT_MUTANT:-}}\" ]; then\n\
             exec \"$@\"\n\
         fi\n\
         trap 'printf grace > \"{}\"' TERM\n\
         while true; do sleep 1; done\n",
        marker.display()
    );
    fs::write(&wrapper, script).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let child = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&dir)
        .args([
            "--test-wrapper",
            "ignore-term-wrapper.sh",
            "--timeout",
            "1",
            "--wrapper-grace",
            "30",
            "--format",
            "json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let pid = child.id();
    let wait_marker_deadline = Instant::now() + Duration::from_secs(30);
    while !marker.exists() {
        assert!(
            Instant::now() < wait_marker_deadline,
            "wrapper never entered grace period"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Send a SINGLE SIGINT while cargo-tmt is waiting in the 30-second wrapper_grace.
    let sent_at = Instant::now();
    let kill_status = Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .unwrap();
    assert!(kill_status.success());

    let output = common::wait_within_limit(child).unwrap();
    let elapsed_after_sigint = sent_at.elapsed();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        // Well under the 30 s grace it would otherwise wait, with room for a loaded machine.
        elapsed_after_sigint < Duration::from_secs(20),
        "single SIGINT during 30s wrapper-grace took {elapsed_after_sigint:?} (expected ~2s)\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        output.status.code(),
        Some(130),
        "expected exit code 130\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let rep: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("expected valid partial JSON report, got error {e}\nstdout:\n{stdout}\nstderr:\n{stderr}")
    });
    assert_eq!(rep["interrupted"], Value::Bool(true));
}
