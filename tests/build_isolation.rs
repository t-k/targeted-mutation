//! What the crate under test sets up for itself does not change what `cargo tmt` finds:
//! its lints and compiler flags, its edition, `errno` between a system call and the code
//! that reads it, and a limit of open files.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;

/// `!=` in an `if` condition, `>=` as the value of a function and bodies whose argument
/// nothing uses once they are replaced: each is rendered in a way some lint objects to.
const SOURCE: &str = r#"
pub fn is_eligible(age: u32) -> bool {
    age >= 18
}

pub fn parse(src: &[u8]) -> Result<u8, String> {
    if src.len() != 1 {
        return Err("len".to_string());
    }
    Ok(src[0])
}

#[cfg(test)]
mod tests {
    use super::{is_eligible, parse};

    #[test]
    fn far_from_the_edge() {
        assert!(!is_eligible(17));
        assert!(is_eligible(20));
    }

    #[test]
    fn runs_but_checks_nothing() {
        let _ = parse(b"a");
        let _ = parse(b"ab");
    }
}
"#;

#[derive(Clone, Copy)]
struct Setup {
    name: &'static str,
    edition: &'static str,
    /// Before the source, in `src/lib.rs`.
    attributes: &'static str,
    /// After `[package]`, in `Cargo.toml`.
    manifest: &'static str,
    cargo_config: &'static str,
    env: &'static [(&'static str, &'static str)],
}

const PLAIN: Setup = Setup {
    name: "plain",
    edition: "2021",
    attributes: "",
    manifest: "",
    cargo_config: "",
    env: &[],
};

const LINTS: [Setup; 8] = [
    Setup {
        name: "lints-table",
        manifest: "[lints.rust]\nsingle_use_lifetimes = \"deny\"\nwarnings = \"deny\"\nunused = \"forbid\"\n",
        ..PLAIN
    },
    // Each of these refused the runtime or a probe by itself.
    Setup {
        name: "lints-of-the-runtime",
        edition: "2024",
        manifest: "[lints.rust]\ndead_code = \"forbid\"\ntrivial_casts = \"deny\"\ntrivial_numeric_casts = \"deny\"\nunreachable_pub = \"deny\"\nunsafe_code = \"forbid\"\nunused_qualifications = \"deny\"\nunused_results = \"deny\"\nvariant_size_differences = \"deny\"\n",
        ..PLAIN
    },
    Setup {
        name: "deny-attribute",
        attributes: "#![deny(warnings)]",
        ..PLAIN
    },
    Setup {
        name: "forbid-attribute",
        edition: "2018",
        attributes: "#![forbid(unsafe_code, unused)]",
        ..PLAIN
    },
    Setup {
        name: "rustflags",
        env: &[("RUSTFLAGS", "-Dwarnings")],
        ..PLAIN
    },
    Setup {
        name: "encoded-rustflags",
        env: &[("CARGO_ENCODED_RUSTFLAGS", "-D\u{1f}warnings")],
        ..PLAIN
    },
    // The crate does not build without the flags of its configuration.
    Setup {
        name: "configured-rustflags",
        attributes: "#![deny(warnings)]\n#[cfg(not(needed))]\ncompile_error!(\"the configured flags are gone\");",
        manifest: "[lints.rust]\nunexpected_cfgs = \"allow\"\n",
        cargo_config: "[build]\nrustflags = [\"--cfg\", \"needed\"]\n",
        ..PLAIN
    },
    Setup {
        name: "configured-for-the-target",
        attributes: "#![deny(warnings)]\n#[cfg(not(needed))]\ncompile_error!(\"the configured flags are gone\");",
        manifest: "[lints.rust]\nunexpected_cfgs = \"allow\"\n",
        cargo_config: "[target.'cfg(unix)']\nrustflags = \"--cfg needed\"\n[target.'cfg(windows)']\nrustflags = \"--cfg needed\"\n",
        ..PLAIN
    },
];

fn package(name: &str, setup: Setup, source: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("build-isolation-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::create_dir_all(dir.join(".cargo")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"isolated\"\nversion = \"0.0.0\"\nedition = \"{}\"\npublish = false\n\n[workspace]\n\n{}",
            setup.edition, setup.manifest
        ),
    )
    .unwrap();
    fs::write(dir.join(".cargo/config.toml"), setup.cargo_config).unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        // One line whatever the attributes are, so that places compare.
        format!("{}{source}", setup.attributes.replace('\n', " ")),
    )
    .unwrap();
    dir
}

fn tmt(dir: &Path, setup: Setup, args: &[&str]) -> Output {
    let mut command = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"));
    for name in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTDOCFLAGS"] {
        command.env_remove(name);
    }
    command
        .arg(dir)
        .args(["--quiet", "--json"])
        .args(args)
        .envs(setup.env.iter().copied())
        .output_within_limit()
        .unwrap()
}

/// What a run came to: how it ended, what it ran and left out, and what it found where.
fn outcome(run: &Output) -> Value {
    let report: Value = serde_json::from_slice(&run.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&run.stderr)));
    let mut found: Vec<String> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            format!(
                "{} line {}: {} {}",
                f["id"], f["line"], f["code"], f["survivors"]
            )
        })
        .collect();
    found.sort();
    let mut outcome = serde_json::Map::new();
    outcome.insert("exit".into(), run.status.code().into());
    outcome.insert("found".into(), found.into());
    for (name, value) in report.as_object().unwrap() {
        if value.is_number() && !name.contains("seconds") {
            outcome.insert(name.clone(), value.clone());
        }
    }
    outcome.into()
}

fn compare_with_plain(mode: &str, args: &[&str], setups: &[Setup]) {
    let run = |setup: Setup| {
        let dir = package(&format!("{mode}-{}", setup.name), setup, SOURCE);
        outcome(&tmt(&dir, setup, args))
    };
    std::thread::scope(|scope| {
        let plain = scope.spawn(|| run(PLAIN));
        let runs: Vec<_> = setups
            .iter()
            .map(|setup| (setup.name, scope.spawn(|| run(*setup))))
            .collect();
        let plain = plain.join().unwrap();
        assert_eq!(plain["exit"], 2, "{plain:#}");
        assert!(plain["found"].as_array().unwrap().len() >= 2, "{plain:#}");
        for (name, run) in runs {
            assert_eq!(run.join().unwrap(), plain, "{mode}: {name}");
        }
    });
}

#[test]
fn lints_do_not_change_what_probes_find() {
    compare_with_plain("probes", &[], &LINTS);
}

#[test]
fn lints_do_not_change_what_source_mutants_find() {
    compare_with_plain("source-only", &["--source-only"], &LINTS);
}

#[test]
fn lints_do_not_change_what_rebuilt_mutants_find() {
    compare_with_plain("rebuild", &["--rebuild"], &LINTS[..3]);
}

/// rustdoc reads the instrumented crate too, with the lints of the crate.
#[test]
fn lints_do_not_refuse_the_crate_of_a_doc_test() {
    let source = SOURCE.replacen(
        "\npub fn is_eligible",
        "\n/// ```\n/// assert!(isolated::is_eligible(30));\n/// ```\npub fn is_eligible",
        1,
    );
    let denying = Setup {
        name: "denying",
        manifest: LINTS[0].manifest,
        ..LINTS[2]
    };
    let [plain, denying] = [PLAIN, denying].map(|setup| {
        let dir = package(&format!("doc-{}", setup.name), setup, &source);
        outcome(&tmt(&dir, setup, &["--doc"]))
    });
    assert_eq!(plain["exit"], 2, "{plain:#}");
    assert_eq!(denying, plain);
}

/// The tests pass on their own; they have to pass with every probe recording. One reads
/// `errno` after the probe of `value == -1` while others keep the runtime busy, the other
/// lowers the limit of open files, in a process of its own, before the first probe.
#[cfg(unix)]
const SYSTEM_CALLS: &str = r#"
use std::io;
use std::os::raw::{c_char, c_int};

EXTERN {
    fn access(path: *const c_char, mode: c_int) -> c_int;
}

pub fn check(path: &std::ffi::CStr) -> io::Result<()> {
    let value = unsafe { access(path.as_ptr(), 0) };
    if value == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn count_up(to: i64) -> i64 {
    (0..100).filter(|n| *n < to).count() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::io::AsRawFd;

    #[test]
    fn missing_files_are_not_found() {
        let missing = std::ffi::CString::new("/no/such/file/anywhere").unwrap();
        // Each thread is new to the runtime: its first probes take every lock there is.
        for round in 0..50 {
            let threads: Vec<_> = (0..16)
                .map(|n| {
                    let missing = missing.clone();
                    std::thread::Builder::new()
                        .name(format!("round-{round}-{n}"))
                        .spawn(move || {
                            let kind = check(&missing).unwrap_err().kind();
                            assert_eq!(count_up(20), 20);
                            kind
                        })
                        .unwrap()
                })
                .collect();
            for thread in threads {
                assert_eq!(thread.join().unwrap(), io::ErrorKind::NotFound);
            }
        }
    }

    #[repr(C)]
    struct Limit {
        soft: u64,
        hard: u64,
    }

    EXTERN {
        fn setrlimit(resource: c_int, limit: *const Limit) -> c_int;
    }

    #[test]
    fn one_open_file_is_enough() {
        if std::env::var_os("ISOLATED_CHILD").is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tests::one_open_file_is_enough", "--nocapture"])
                .env("ISOLATED_CHILD", "1")
                .output()
                .unwrap();
            assert!(child.status.success(), "{child:?}");
            return;
        }
        let next = std::fs::File::open("/dev/null").unwrap().as_raw_fd() as u64;
        let limit = Limit { soft: next + 1, hard: next + 1 };
        let nofile = if cfg!(target_os = "linux") { 7 } else { 8 };
        assert_eq!(unsafe { setrlimit(nofile, &limit) }, 0);
        assert_eq!(count_up(3), 3);
        std::fs::File::open("/dev/null").unwrap();
    }
}
"#;

#[cfg(unix)]
#[test]
fn tests_of_system_calls_pass_with_probes_in_every_edition() {
    std::thread::scope(|scope| {
        for (edition, block) in [
            ("2018", "extern \"C\""),
            ("2021", "extern \"C\""),
            ("2024", "unsafe extern \"C\""),
        ] {
            scope.spawn(move || {
                let setup = Setup { edition, ..PLAIN };
                let source = SYSTEM_CALLS.replace("EXTERN", block);
                let dir = package(&format!("system-calls-{edition}"), setup, &source);
                let run = tmt(&dir, setup, &[]);
                let found = outcome(&run);
                assert!(
                    matches!(run.status.code(), Some(0 | 2)),
                    "{edition}: {found:#}\n{}",
                    String::from_utf8_lossy(&run.stderr)
                );
                assert!(found["mutants_run"].as_u64() > Some(0), "{found:#}");
            });
        }
    });
}
