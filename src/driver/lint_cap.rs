//! Keeps the lints of the crate under test from refusing generated code.
//!
//! A crate may turn any lint into an error (`[lints]`, `#![deny(warnings)]`,
//! `RUSTFLAGS=-Dwarnings`). The probes, the injected runtime and the source mutants are not
//! written to its rules: a probe refused for its parentheses is a site nobody looks at, and
//! a refused runtime is a run without a result. Every build of the working copy therefore
//! gets `--cap-lints=allow`, which even `forbid` gives way to.
//!
//! Cargo takes compiler flags from one source only, the first of `CARGO_ENCODED_RUSTFLAGS`,
//! `RUSTFLAGS`, the matching `target.*.rustflags` and `build.rustflags`. Setting one of the
//! first two where the user has not would drop what a `.cargo/config.toml` says (a linker,
//! `--cfg tokio_unstable`), so the flag is added to the source that cargo already uses.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::*;

const CAP: &str = "--cap-lints=allow";

/// What a command that compiles the working copy is given.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct LintCap {
    env: Vec<(String, OsString)>,
    /// `--config` values.
    config: Vec<String>,
}

/// Which tool the flags are for.
#[derive(Clone, Copy, PartialEq)]
enum Flags {
    Rustc,
    Rustdoc,
}

impl Flags {
    /// The key in cargo's configuration; in capitals, the environment variable.
    fn key(self) -> &'static str {
        match self {
            Flags::Rustc => "rustflags",
            Flags::Rustdoc => "rustdocflags",
        }
    }
}

type Env = [(OsString, OsString)];

fn value_of<'a>(env: &'a Env, name: &str) -> Option<&'a OsStr> {
    env.iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_os_str())
}

/// The cap before `flags`: of several caps the compiler takes the first.
fn capped(separator: &str, flags: &OsStr) -> OsString {
    let mut value = OsString::from(CAP);
    if !flags.is_empty() {
        value.push(separator);
        value.push(flags);
    }
    value
}

impl LintCap {
    /// For cargo started in `dir` with the environment of this process.
    pub(super) fn for_directory(dir: &Path) -> LintCap {
        let env: Vec<_> = std::env::vars_os().collect();
        Self::resolve(dir, &env)
    }

    fn resolve(dir: &Path, env: &Env) -> LintCap {
        let mut cap = LintCap::default();
        let mut configured = None;
        for flags in [Flags::Rustc, Flags::Rustdoc] {
            let key = flags.key();
            let plain = key.to_uppercase();
            let encoded = format!("CARGO_ENCODED_{plain}");
            // A variable that is set but empty still hides the configuration.
            if let Some(value) = value_of(env, &encoded) {
                cap.env.push((encoded, capped("\u{1f}", value)));
            } else if let Some(value) = value_of(env, &plain) {
                cap.env.push((plain, capped(" ", value)));
            } else {
                let configuration = configured.get_or_insert_with(|| Configuration::read(dir, env));
                cap.add_to_configured(flags, configuration, dir, env);
            }
        }
        cap
    }

    fn add_to_configured(
        &mut self,
        flags: Flags,
        configuration: &Configuration,
        dir: &Path,
        env: &Env,
    ) {
        let key = flags.key();
        let build_env = format!("CARGO_BUILD_{}", key.to_uppercase());
        let from_env = value_of(env, &build_env).unwrap_or_default();
        let targets = configuration.targets(flags, env);
        let triples = |targets: &BTreeSet<String>| {
            let built_for = configuration.built_for(dir, env);
            targets
                .iter()
                .find(|key| built_for.contains(&env_triple(key)))
                .cloned()
        };
        // Cargo joins this variable with the files, whether they have a string or a list.
        let for_build = |cap: &mut LintCap| {
            cap.env.push((build_env.clone(), capped(" ", from_env)));
        };
        if targets.is_empty() {
            return for_build(self);
        }
        if flags == Flags::Rustdoc {
            // Cargo reads these from a triple's table only, not from `cfg(...)`.
            match triples(&targets) {
                Some(triple) => {
                    let name = format!(
                        "CARGO_TARGET_{}_{}",
                        env_triple(&triple),
                        key.to_uppercase()
                    );
                    let own = value_of(env, &name).unwrap_or_default().to_owned();
                    self.env.push((name, capped(" ", &own)));
                }
                None => for_build(self),
            }
            return;
        }
        // Any `target` table that applies hides `build.rustflags`: a table that always
        // applies is added for the cap, and the hidden flags are given again where none of
        // the user's own tables applies, which cargo itself decides.
        self.config
            .push(target_table("cfg(all(not(any())))", &[CAP.to_owned()]));
        let mut hidden = configuration.build_rustflags.clone();
        hidden.extend(
            from_env
                .to_string_lossy()
                .split_whitespace()
                .map(str::to_owned),
        );
        if !hidden.is_empty() && triples(&targets).is_none() {
            let cfgs: Vec<&str> = targets
                .iter()
                .filter_map(|key| key.trim().strip_prefix("cfg(")?.strip_suffix(')'))
                .collect();
            self.config.push(target_table(
                &format!("cfg(not(any({})))", cfgs.join(", ")),
                &hidden,
            ));
        }
    }

    /// Gives `command`, a cargo command with its subcommand, what it needs.
    pub(super) fn apply(&self, command: &mut Command) {
        for value in &self.config {
            command.args(["--config", value]);
        }
        command.envs(self.env.iter().map(|(name, value)| (name, value)));
    }
}

/// `target.'<key>'.rustflags = [...]` as an argument of `--config`.
fn target_table(key: &str, flags: &[String]) -> String {
    let quoted = |text: &str| toml_edit::Value::from(text).to_string().trim().to_owned();
    let list: toml_edit::Array = flags.iter().map(String::as_str).collect();
    format!("target.{}.rustflags={list}", quoted(key))
}

/// A triple as it stands in the name of an environment variable.
fn env_triple(triple: &str) -> String {
    triple.to_uppercase().replace(['-', '.'], "_")
}

/// The compiler flags in cargo's configuration files.
#[derive(Default)]
struct Configuration {
    /// The keys of the `target` tables with flags of each kind.
    rustc_targets: BTreeSet<String>,
    rustdoc_targets: BTreeSet<String>,
    /// `build.rustflags` of every file, in the order cargo joins them.
    build_rustflags: Vec<String>,
    /// `build.target` of the nearest file.
    build_target: Vec<String>,
}

impl Configuration {
    fn read(dir: &Path, env: &Env) -> Configuration {
        let mut directories: Vec<PathBuf> =
            dir.ancestors().map(|above| above.join(".cargo")).collect();
        let home = value_of(env, "CARGO_HOME")
            .filter(|home| !home.is_empty())
            .map(|home| dir.join(home))
            .or_else(|| Some(Path::new(value_of(env, "HOME")?).join(".cargo")));
        directories.extend(home.filter(|home| !directories.contains(home)));
        let mut configuration = Configuration::default();
        // The nearest file comes last: cargo puts its lists last, and its values win.
        for directory in directories.iter().rev() {
            // Cargo reads the old name where both are there.
            let file = [directory.join("config"), directory.join("config.toml")]
                .into_iter()
                .find(|file| file.is_file());
            if let Some(file) = file {
                configuration.add_file(&file);
            }
        }
        configuration
    }

    fn add_file(&mut self, file: &Path) {
        each_included(file, 0, &mut |_, document| {
            if let Some(document) = document {
                self.add_document(document);
            }
        });
    }

    fn add_document(&mut self, document: &toml_edit::DocumentMut) {
        if let Some(build) = document.get("build").and_then(|item| item.as_table_like()) {
            self.build_rustflags
                .extend(build.get("rustflags").map(strings).unwrap_or_default());
            if let Some(target) = build.get("target") {
                self.build_target = match target.as_str() {
                    Some(target) => vec![target.to_owned()],
                    None => strings(target),
                };
            }
        }
        let targets = document.get("target").and_then(|item| item.as_table_like());
        for (key, table) in targets.into_iter().flat_map(|targets| targets.iter()) {
            for (flags, keys) in [
                (Flags::Rustc, &mut self.rustc_targets),
                (Flags::Rustdoc, &mut self.rustdoc_targets),
            ] {
                if table
                    .get(flags.key())
                    .is_some_and(|item| !strings(item).is_empty())
                {
                    keys.insert(key.to_owned());
                }
            }
        }
    }

    /// The `target` tables with flags of this kind, those of the environment included.
    fn targets(&self, flags: Flags, env: &Env) -> BTreeSet<String> {
        let suffix = format!("_{}", flags.key().to_uppercase());
        let mut keys = match flags {
            Flags::Rustc => self.rustc_targets.clone(),
            Flags::Rustdoc => self.rustdoc_targets.clone(),
        };
        for (name, value) in env {
            if let Some(triple) = name
                .to_str()
                .and_then(|name| name.strip_prefix("CARGO_TARGET_")?.strip_suffix(&suffix))
                && !value.to_string_lossy().trim().is_empty()
            {
                keys.insert(triple.to_owned());
            }
        }
        keys
    }

    /// The triples cargo builds the tests for, as in an environment variable.
    fn built_for(&self, dir: &Path, env: &Env) -> Vec<String> {
        if let Some(target) = value_of(env, "CARGO_BUILD_TARGET").filter(|t| !t.is_empty()) {
            return vec![env_triple(&target.to_string_lossy())];
        }
        if !self.build_target.is_empty() {
            return self.build_target.iter().map(|t| env_triple(t)).collect();
        }
        let version = Command::new("rustc").arg("-vV").current_dir(dir).output();
        version
            .iter()
            .flat_map(|output| output.stdout.split(|byte| *byte == b'\n'))
            .filter_map(|line| line.strip_prefix(b"host: "))
            .map(|host| env_triple(String::from_utf8_lossy(host).trim()))
            .collect()
    }
}

/// Calls `visit` with the text of a configuration file, and what it says if it is TOML,
/// after the files that it includes, each with those it includes. A file that cannot be
/// read is left out: cargo reports it.
pub(super) fn each_included(
    file: &Path,
    depth: u8,
    visit: &mut dyn FnMut(&str, Option<&toml_edit::DocumentMut>),
) {
    let Ok(text) = fs::read_to_string(file) else {
        return;
    };
    let document = text.parse::<toml_edit::DocumentMut>().ok();
    let include = document
        .as_ref()
        .and_then(|document| document.get("include"));
    if let Some(include) = include.filter(|_| depth < 16) {
        let base = file.parent().unwrap_or(Path::new(""));
        for path in included(include) {
            each_included(&base.join(path), depth + 1, visit);
        }
    }
    visit(&text, document.as_ref());
}

/// A list of flags: an array, or a string that cargo splits at white space.
fn strings(item: &toml_edit::Item) -> Vec<String> {
    match (item.as_str(), item.as_array()) {
        (Some(text), _) => text.split_whitespace().map(str::to_owned).collect(),
        (None, Some(list)) => list
            .iter()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect(),
        (None, None) => vec![],
    }
}

/// The paths of `include`: a string, or a list of strings and of tables with a `path`.
fn included(item: &toml_edit::Item) -> Vec<String> {
    if let Some(path) = item.as_str() {
        return vec![path.to_owned()];
    }
    let path_of = |table: &dyn toml_edit::TableLike| {
        table
            .get("path")
            .and_then(|path| path.as_str())
            .map(str::to_owned)
    };
    if let Some(tables) = item.as_array_of_tables() {
        return tables.iter().filter_map(|table| path_of(table)).collect();
    }
    item.as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| match value.as_str() {
            Some(path) => Some(path.to_owned()),
            None => path_of(value.as_inline_table()?),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of its own, away from any `.cargo` of this repository.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tmt-lint-cap-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn write(file: &Path, text: &str) {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    /// The `--cfg` names and the caps that cargo hands the compiler for the crate.
    fn flags_cargo_uses(package: &Path, env: &Env, cap: Option<&LintCap>) -> Vec<String> {
        let log = package.join("args.log");
        let _ = fs::remove_file(&log);
        let mut command = Command::new("cargo");
        command.args(["check", "--offline", "--quiet"]);
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy();
            if text.ends_with("RUSTFLAGS")
                || text.ends_with("RUSTDOCFLAGS")
                || text.starts_with("CARGO_")
            {
                command.env_remove(&name);
            }
        }
        command
            .current_dir(package)
            .envs(env.iter().map(|(name, value)| (name, value)))
            .env("RUSTC_WRAPPER", package.join("log-args"))
            .env("ARGS_LOG", &log);
        if let Some(cap) = cap {
            cap.apply(&mut command);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut flags: Vec<String> = fs::read_to_string(&log)
            .unwrap()
            .lines()
            .filter(|arg| arg.starts_with("seen_") || arg.starts_with("--cap-lints"))
            .map(str::to_owned)
            .collect();
        flags.sort();
        flags
    }

    /// Cargo itself is the judge: with the cap it must hand the compiler what it does
    /// without, and the cap. (`tests/data/lint_cap.pict.tsv`, `formal/pict/lint_cap.pict`)
    #[cfg(unix)]
    #[test]
    fn the_cap_joins_the_flags_cargo_uses_and_hides_none() {
        use std::os::unix::fs::PermissionsExt;
        let version = Command::new("rustc").arg("-vV").output().unwrap();
        let host = String::from_utf8(version.stdout)
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("host: ").map(str::to_owned))
            .unwrap();
        let cargo_version = Command::new("cargo").arg("--version").output().unwrap();
        let supports_config_include = String::from_utf8(cargo_version.stdout)
            .ok()
            .and_then(|s| s.split_whitespace().nth(1).map(str::to_owned))
            .and_then(|v| {
                let mut parts = v.split('.');
                let major: u32 = parts.next()?.parse().ok()?;
                let minor: u32 = parts.next()?.parse().ok()?;
                Some((major, minor) >= (1, 90))
            })
            .unwrap_or(false);
        let rows: Vec<Vec<&str>> = include_str!("../../tests/data/lint_cap.pict.tsv")
            .lines()
            .skip(1)
            .map(|row| row.trim_end().split('\t').collect())
            .collect();
        let check = |index: usize, row: &[&str]| {
            let [
                encoded,
                plain,
                build,
                build_env,
                cfg,
                triple,
                target_env,
                place,
            ] = row
            else {
                panic!("bad PICT row: {row:?}");
            };
            if *place == "included" && !supports_config_include {
                return;
            }
            let dir = scratch(&format!("row-{index}"));
            let (home, package) = (dir.join("home"), dir.join("above/package"));
            write(
                &package.join("Cargo.toml"),
                "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
            );
            write(&package.join("src/lib.rs"), "");
            let wrapper = package.join("log-args");
            write(
                &wrapper,
                "#!/bin/sh\ncase \" $* \" in *' --crate-name p '*) printf '%s\\n' \"$@\" > \"$ARGS_LOG\";; esac\nexec \"$@\"\n",
            );
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
            let mut config = match *build {
                "list" => "[build]\nrustflags = [\"--cfg\", \"seen_build\"]\n".to_owned(),
                "string" => "[build]\nrustflags = \"--cfg seen_build\"\n".to_owned(),
                _ => String::new(),
            };
            let mut table = |key: &str, name: &str| {
                config += &format!("[target.'{key}']\nrustflags = [\"--cfg\", \"{name}\"]\n");
            };
            match *cfg {
                "applies" => table("cfg(unix)", "seen_cfg"),
                "other" => table("cfg(all(windows, target_env = \"msvc\"))", "seen_other_cfg"),
                _ => {}
            }
            match *triple {
                "host" => table(&host, "seen_triple"),
                "other" => table("wasm32-unknown-unknown", "seen_other_triple"),
                _ => {}
            }
            write(&home.join("config.toml"), "");
            let file = match *place {
                "package" => package.join(".cargo/config.toml"),
                "above" => dir.join("above/.cargo/config"),
                "included" => {
                    write(
                        &package.join(".cargo/config.toml"),
                        "include = [{ path = \"more.toml\" }]\n",
                    );
                    package.join(".cargo/more.toml")
                }
                _ => home.join("config.toml"),
            };
            write(&file, &config);
            let mut env: Vec<(OsString, OsString)> =
                vec![("CARGO_HOME".into(), home.clone().into())];
            let mut set = |name: &str, value: &str| env.push((name.into(), value.into()));
            match *encoded {
                "set" => set("CARGO_ENCODED_RUSTFLAGS", "--cfg\u{1f}seen_encoded"),
                "empty" => set("CARGO_ENCODED_RUSTFLAGS", ""),
                _ => {}
            }
            match *plain {
                "set" => set("RUSTFLAGS", "--cfg seen_plain"),
                "empty" => set("RUSTFLAGS", ""),
                _ => {}
            }
            if *build_env == "set" {
                set("CARGO_BUILD_RUSTFLAGS", "--cfg seen_build_env");
            }
            if *target_env == "host" {
                set(
                    &format!("CARGO_TARGET_{}_RUSTFLAGS", env_triple(&host)),
                    "--cfg seen_target_env",
                );
            }
            let cap = LintCap::resolve(&package, &env);
            let mut expected = flags_cargo_uses(&package, &env, None);
            expected.push(CAP.to_owned());
            expected.sort();
            assert_eq!(
                flags_cargo_uses(&package, &env, Some(&cap)),
                expected,
                "{row:?}: {cap:?}"
            );
            let _ = fs::remove_dir_all(&dir);
        };
        // Cargo runs twice for each row: the rows share the cores.
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    loop {
                        let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(row) = rows.get(index) else { break };
                        check(index, row);
                    }
                });
            }
        });
    }

    fn env(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect()
    }

    #[test]
    fn a_file_that_includes_itself_is_read_a_limited_number_of_times() {
        let dir = scratch("cycle");
        let home = dir.join("home").to_string_lossy().into_owned();
        write(
            &dir.join(".cargo/config.toml"),
            "include = \"config.toml\"\n[build]\nrustflags = \"-v\"\n",
        );
        let configuration = Configuration::read(&dir, &env(&[("CARGO_HOME", &home)]));
        assert_eq!(configuration.build_rustflags.len(), 17);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rustdoc_gets_the_cap_from_the_source_it_reads() {
        let dir = scratch("rustdoc");
        let home = dir.join("home").to_string_lossy().into_owned();
        let of = |config: &str, more: &[(&str, &str)]| {
            write(&dir.join(".cargo/config.toml"), config);
            let mut pairs = vec![("CARGO_HOME", home.as_str())];
            pairs.extend(more);
            LintCap::resolve(&dir, &env(&pairs))
                .env
                .into_iter()
                .filter(|(name, _)| name.contains("RUSTDOCFLAGS"))
                .map(|(name, value)| (name, value.into_string().unwrap()))
                .collect::<Vec<_>>()
        };
        let one = |name: &str, value: &str| vec![(name.to_owned(), value.to_owned())];
        assert_eq!(of("", &[]), one("CARGO_BUILD_RUSTDOCFLAGS", CAP));
        assert_eq!(
            of("", &[("RUSTDOCFLAGS", "-Dwarnings")]),
            one("RUSTDOCFLAGS", "--cap-lints=allow -Dwarnings")
        );
        let table = "[target.aarch64-unknown-none]\nrustdocflags = \"--cfg a\"\n";
        assert_eq!(of(table, &[]), one("CARGO_BUILD_RUSTDOCFLAGS", CAP));
        assert_eq!(
            of(table, &[("CARGO_BUILD_TARGET", "aarch64-unknown-none")]),
            one("CARGO_TARGET_AARCH64_UNKNOWN_NONE_RUSTDOCFLAGS", CAP)
        );
        assert_eq!(
            of(
                &format!("[build]\ntarget = \"aarch64-unknown-none\"\n{table}"),
                &[("CARGO_TARGET_AARCH64_UNKNOWN_NONE_RUSTDOCFLAGS", "--cfg b")]
            ),
            one(
                "CARGO_TARGET_AARCH64_UNKNOWN_NONE_RUSTDOCFLAGS",
                "--cap-lints=allow --cfg b"
            )
        );
        // Cargo does not read `rustdocflags` from such a table.
        assert_eq!(
            of("[target.'cfg(unix)']\nrustdocflags = \"--cfg a\"\n", &[]),
            one("CARGO_BUILD_RUSTDOCFLAGS", CAP)
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
