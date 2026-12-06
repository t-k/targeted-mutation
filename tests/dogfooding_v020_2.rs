//! Integration tests for v0.20.2 cross-language dogfooding follow-ups:
//! - Automatic `PROPTEST_DISABLE_FAILURE_PERSISTENCE=1` in isolated working copies
//!   when no existing `proptest-regressions` files exist in the runner's scope.
//! - Preservation of committed `proptest-regressions/` and `*.proptest-regressions`
//!   files (and explicit parent `PROPTEST_DISABLE_FAILURE_PERSISTENCE` values).

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;

const PROPTEST_ENV: &str = "PROPTEST_DISABLE_FAILURE_PERSISTENCE";

fn temp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("dogfood-v020-2-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_crate(dir: &Path, name: &str, lib_rs: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n"
        ),
    )
    .unwrap();
    fs::write(dir.join("src/lib.rs"), lib_rs).unwrap();
}

#[test]
fn disables_proptest_persistence_when_no_regressions_exist() {
    let dir = temp_dir("no-regressions");
    let work = temp_dir("no-regressions-work");
    write_crate(
        &dir,
        "no_regressions",
        r#"
pub fn check(x: i32) -> bool {
    x > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_persistence_disabled_and_catches_mutant() {
        assert_eq!(
            std::env::var("PROPTEST_DISABLE_FAILURE_PERSISTENCE").ok().as_deref(),
            Some("1"),
            "expected cargo-tmt to disable proptest failure persistence when no regression files exist"
        );
        assert!(check(1));
        assert!(!check(0));
        assert!(!check(-1));
    }
}
"#,
    );

    let output = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&dir)
        .args(["--no-config", "--work-dir"])
        .arg(&work)
        .env_remove(PROPTEST_ENV)
        .env_remove("TMT_KEEP_PROPTEST_PERSISTENCE")
        .args(["--format", "json"])
        .output_within_limit()
        .unwrap();
    assert!(
        output.status.success(),
        "expected exit 0, got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["mutants_killed"].as_u64().unwrap_or(0) > 0,
        "expected mutants killed, got: {report}"
    );
    assert!(
        !dir.join("proptest-regressions").exists(),
        "source tree must never receive proptest-regressions"
    );
    assert!(
        !work.join("src/proptest-regressions").exists(),
        "isolated copy must not accumulate proptest-regressions"
    );
}

#[test]
fn preserves_committed_proptest_regressions_dir_and_with_source_file() {
    for (case_name, rel_path) in [
        ("dir", "proptest-regressions/lib.txt"),
        ("with-source", "tests/props.proptest-regressions"),
    ] {
        let dir = temp_dir(&format!("with-regressions-{case_name}"));
        let work = temp_dir(&format!("with-regressions-{case_name}-work"));
        write_crate(
            &dir,
            "with_regressions",
            r#"
pub fn check(x: i32) -> bool {
    x > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_proptest_persistence_enabled_for_existing_regressions() {
        assert!(
            std::env::var_os("PROPTEST_DISABLE_FAILURE_PERSISTENCE").is_none(),
            "cargo-tmt must not disable proptest persistence when regression files are present"
        );
        assert!(check(1));
        assert!(!check(0));
        assert!(!check(-1));
    }
}
"#,
        );
        let regression_file = dir.join(rel_path);
        fs::create_dir_all(regression_file.parent().unwrap()).unwrap();
        fs::write(
            &regression_file,
            "cc 0000000000000000000000000000000000000000000000000000000000000000\n",
        )
        .unwrap();

        let output = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
            .arg(&dir)
            .args(["--no-config", "--work-dir"])
            .arg(&work)
            .env_remove(PROPTEST_ENV)
            .args(["--format", "json"])
            .output_within_limit()
            .unwrap();
        assert!(
            output.status.success(),
            "case {case_name}: expected exit 0, got {:?}\nstdout: {}\nstderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn respects_explicit_parent_proptest_disable_env_value() {
    let dir = temp_dir("parent-env");
    let work = temp_dir("parent-env-work");
    write_crate(
        &dir,
        "parent_env",
        r#"
pub fn check(x: i32) -> bool {
    x > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_parent_env_value_verbatim() {
        assert_eq!(
            std::env::var("PROPTEST_DISABLE_FAILURE_PERSISTENCE").ok().as_deref(),
            Some("custom-from-user")
        );
        assert!(check(1));
        assert!(!check(0));
        assert!(!check(-1));
    }
}
"#,
    );

    let output = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&dir)
        .args(["--no-config", "--work-dir"])
        .arg(&work)
        .env(PROPTEST_ENV, "custom-from-user")
        .args(["--format", "json"])
        .output_within_limit()
        .unwrap();
    assert!(
        output.status.success(),
        "expected exit 0, got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn preserves_workspace_root_proptest_regressions_for_root_lib_member() {
    let dir = temp_dir("workspace-root-regressions");
    let work = temp_dir("workspace-root-regressions-work");
    fs::create_dir_all(dir.join("member")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"member\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("member/Cargo.toml"),
        "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\npath = \"lib.rs\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("member/lib.rs"),
        r#"
pub fn check(x: i32) -> bool {
    x > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_workspace_root_regression_file_enabled() {
        assert!(
            std::env::var_os("PROPTEST_DISABLE_FAILURE_PERSISTENCE").is_none(),
            "workspace-root proptest-regressions/ must keep proptest persistence enabled"
        );
        assert!(check(1));
        assert!(!check(0));
        assert!(!check(-1));
    }
}
"#,
    )
    .unwrap();
    fs::create_dir_all(dir.join("proptest-regressions")).unwrap();
    fs::write(
        dir.join("proptest-regressions/lib.txt"),
        "cc 0000000000000000000000000000000000000000000000000000000000000000\n",
    )
    .unwrap();

    let output = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&dir)
        .args(["-p", "member", "--no-config", "--work-dir"])
        .arg(&work)
        .env_remove(PROPTEST_ENV)
        .env_remove("TMT_KEEP_PROPTEST_PERSISTENCE")
        .args(["--format", "json"])
        .output_within_limit()
        .unwrap();
    assert!(
        output.status.success(),
        "expected exit 0, got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn supports_tmt_keep_proptest_persistence_opt_out() {
    let dir = temp_dir("keep-opt-out");
    let work = temp_dir("keep-opt-out-work");
    write_crate(
        &dir,
        "keep_opt_out",
        r#"
pub fn check(x: i32) -> bool {
    x > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opts_out_of_automatic_proptest_disable() {
        assert!(
            std::env::var_os("PROPTEST_DISABLE_FAILURE_PERSISTENCE").is_none(),
            "TMT_KEEP_PROPTEST_PERSISTENCE=1 must prevent auto-injection"
        );
        assert!(check(1));
        assert!(!check(0));
        assert!(!check(-1));
    }
}
"#,
    );

    let output = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&dir)
        .args(["--no-config", "--work-dir"])
        .arg(&work)
        .env_remove(PROPTEST_ENV)
        .env("TMT_KEEP_PROPTEST_PERSISTENCE", "1")
        .args(["--format", "json"])
        .output_within_limit()
        .unwrap();
    assert!(
        output.status.success(),
        "expected exit 0, got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn detects_build_script_generated_proptest_regressions_in_copy() {
    let dir = temp_dir("build-rs-regressions");
    let work = temp_dir("build-rs-regressions-work");
    write_crate(
        &dir,
        "build_rs_regressions",
        r#"
pub fn check(x: i32) -> bool {
    x > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_persistence_for_build_generated_regressions() {
        assert!(
            std::env::var_os("PROPTEST_DISABLE_FAILURE_PERSISTENCE").is_none(),
            "build.rs-generated proptest-regressions/ must keep proptest persistence enabled"
        );
        assert!(check(1));
        assert!(!check(0));
        assert!(!check(-1));
    }
}
"#,
    );
    fs::write(
        dir.join("build.rs"),
        r#"
use std::fs;
use std::path::Path;

fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let reg_dir = Path::new(&manifest_dir).join("proptest-regressions");
    fs::create_dir_all(&reg_dir).unwrap();
    fs::write(
        reg_dir.join("lib.txt"),
        "cc 0000000000000000000000000000000000000000000000000000000000000000\n",
    )
    .unwrap();
}
"#,
    )
    .unwrap();

    let output = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(&dir)
        .args(["--no-config", "--work-dir"])
        .arg(&work)
        .env_remove(PROPTEST_ENV)
        .env_remove("TMT_KEEP_PROPTEST_PERSISTENCE")
        .args(["--format", "json"])
        .output_within_limit()
        .unwrap();
    assert!(
        output.status.success(),
        "expected exit 0, got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !dir.join("proptest-regressions").exists(),
        "build.rs must run in the isolated copy, leaving the source tree clean"
    );
}
