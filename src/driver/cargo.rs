//! Cargo metadata, JSON build output parsing, dependency tracking, and built-source reachability.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::instrument::{self, KnownCfg, TargetCfg};
use crate::reverts;

use super::*;

#[derive(Deserialize)]
pub(super) struct Metadata {
    pub(super) packages: Vec<Package>,
    pub(super) workspace_root: PathBuf,
    pub(super) target_directory: PathBuf,
}

#[derive(Deserialize)]
pub(super) struct Package {
    pub(super) name: String,
    #[serde(default)]
    pub(super) version: String,
    #[serde(default)]
    pub(super) dependencies: Vec<Dependency>,
    pub(super) features: BTreeMap<String, Vec<String>>,
    pub(super) manifest_path: PathBuf,
    pub(super) targets: Vec<Target>,
}

/// Keep paths relative until the runner's working copy is known.
#[derive(Clone)]
pub(super) struct CargoPackageSpec {
    pub(super) relative: PathBuf,
    pub(super) fragment: String,
}

impl CargoPackageSpec {
    pub(super) fn at(&self, copy: &Path) -> String {
        let dir = copy.join(&self.relative);
        #[cfg(unix)]
        let url = {
            use std::os::unix::ffi::OsStrExt;
            let mut bytes = dir.as_os_str().as_bytes();
            while bytes.len() > 1 && bytes.last() == Some(&b'/') {
                bytes = &bytes[..bytes.len() - 1];
            }
            let mut url = String::from("path+file://");
            push_url_path_bytes(&mut url, bytes);
            url
        };
        #[cfg(not(unix))]
        let url = cargo_path_url(&dir.to_string_lossy(), cfg!(windows));
        format!("{url}#{}", self.fragment)
    }
}

fn push_url_path_bytes(url: &mut String, bytes: &[u8]) {
    use std::fmt::Write;
    for &byte in bytes {
        // Matches WHATWG PATH_SEGMENT (used by `url::Url::from_file_path`) plus `\`.
        if (0x21..=0x7E).contains(&byte) && !b"\"#%<>?\\`{}".contains(&byte) {
            url.push(byte as char);
        } else {
            write!(url, "%{byte:02X}").unwrap();
        }
    }
}

#[cfg(any(test, not(unix)))]
pub(super) fn cargo_path_url(path: &str, windows: bool) -> String {
    let mut url = String::from("path+file://");
    if !windows {
        let mut bytes = path.as_bytes();
        while bytes.len() > 1 && bytes.last() == Some(&b'/') {
            bytes = &bytes[..bytes.len() - 1];
        }
        push_url_path_bytes(&mut url, bytes);
        return url;
    }
    let unc = if path.len() >= 8 && path[..8].eq_ignore_ascii_case(r"\\?\UNC\") {
        Some(&path[8..])
    } else if !path.starts_with(r"\\?\") {
        path.strip_prefix(r"\\")
    } else {
        None
    };
    if let Some(unc) = unc {
        let normalized = unc.replace('\\', "/");
        let trimmed = normalized.trim_end_matches('/');
        let (host, rest) = trimmed.split_once('/').unwrap_or((trimmed, ""));
        url.push_str(&host.to_ascii_lowercase());
        url.push('/');
        push_url_path_bytes(&mut url, rest.as_bytes());
        return url;
    }
    let normalized = path
        .strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('\\', "/");
    let trimmed =
        if normalized.len() == 3 && normalized.as_bytes()[1] == b':' && normalized.ends_with('/') {
            normalized.as_str()
        } else {
            let stripped = normalized.trim_end_matches('/');
            if stripped.len() == 2 && stripped.as_bytes()[1] == b':' {
                // Preserve the slash for drive roots such as `C:\`.
                &normalized[..3]
            } else {
                stripped
            }
        };
    if !trimmed.starts_with('/') {
        url.push('/');
    }
    push_url_path_bytes(&mut url, trimmed.as_bytes());
    url
}

pub(super) fn package_flags(packages: &[CargoPackageSpec], copy: &Path) -> Vec<String> {
    packages
        .iter()
        .flat_map(|p| ["-p".to_owned(), p.at(copy)])
        .collect()
}

impl Package {
    pub(super) fn cargo_spec(&self, relative: PathBuf) -> CargoPackageSpec {
        let fragment = if self.version.is_empty() {
            self.name.clone()
        } else {
            format!("{}@{}", self.name, self.version)
        };
        CargoPackageSpec { relative, fragment }
    }

    /// Only count features we can establish without resolving the dependency graph.
    #[cfg(test)]
    pub(super) fn enabled_local_features(
        &self,
        workspace: &Path,
        cargo: &CargoConfig,
    ) -> BTreeSet<&str> {
        self.enabled_local_features_in_workspace(workspace, cargo, false)
    }

    pub(super) fn enabled_local_features_in_workspace(
        &self,
        workspace: &Path,
        cargo: &CargoConfig,
        virtual_workspace: bool,
    ) -> BTreeSet<&str> {
        if cargo.all_features {
            return self.features.keys().map(String::as_str).collect();
        }
        let mut pending = Vec::new();
        if !cargo.no_default_features {
            pending.push("default");
        }
        // With resolver 1, unqualified CLI features only apply to the workspace root package;
        // in a virtual workspace (no root package), `-p <pkg> -F <feat>` applies to `<pkg>`.
        let at_workspace_root = self.manifest_path.parent() == Some(workspace);
        for feature in cargo
            .features
            .iter()
            .flat_map(|features| features.split(|c: char| c == ',' || c.is_whitespace()))
        {
            match feature.split_once('/') {
                Some((package, name)) if package == self.name => pending.push(name),
                None if at_workspace_root
                    || (virtual_workspace && self.features.contains_key(feature)) =>
                {
                    pending.push(feature);
                }
                _ => {}
            }
        }
        let mut enabled = BTreeSet::new();
        while let Some(feature) = pending.pop() {
            if let Some((name, activates)) = self.features.get_key_value(feature)
                && enabled.insert(name.as_str())
            {
                pending.extend(activates.iter().map(String::as_str));
            }
        }
        enabled
    }
}

pub(super) fn find_package<'a>(packages: &'a [Package], spec: &str) -> Option<&'a Package> {
    if let Some((name, version)) = spec.split_once('@') {
        packages
            .iter()
            .find(|p| p.name == name && p.version == version)
    } else {
        packages.iter().find(|p| p.name == spec)
    }
}

/// What to say of a package spec that names no package: the names it may have been meant
/// for, or else the packages there are.
pub(super) fn no_such_package(packages: &[Package], spec: &str) -> String {
    let bare = spec.split_once('@').map_or(spec, |(name, _)| name);
    let hint = match nearest_packages(packages, bare).as_slice() {
        [] => format!(
            "the packages of the workspace: {}",
            listed(packages.iter().map(|p| p.name.as_str()))
        ),
        [same] if same.name == bare => {
            format!("did you mean `{}@{}`?", same.name, same.version)
        }
        near => {
            let names: Vec<String> = near.iter().map(|p| format!("`{}`", p.name)).collect();
            format!("did you mean {}?", names.join(" or "))
        }
    };
    format!(
        "no package `{}` in the workspace ({})",
        crate::report::sanitize_inline(spec),
        crate::report::sanitize_inline(&hint)
    )
}

/// The packages whose names differ from `name` by `-`/`_` or case only; without one, those
/// that are the fewest edits away, if that is few for the length of the name.
fn nearest_packages<'a>(packages: &'a [Package], name: &str) -> Vec<&'a Package> {
    let key = crate::config::package_name_key(name);
    let allowed = (key.chars().count() / 3).min(3);
    let distances: Vec<(usize, &Package)> = packages
        .iter()
        .map(|p| {
            let other = crate::config::package_name_key(&p.name);
            (crate::baseline::levenshtein(&key, &other), p)
        })
        .filter(|(distance, _)| *distance <= allowed)
        .collect();
    let least = distances.iter().map(|(distance, _)| *distance).min();
    distances
        .into_iter()
        .filter(|(distance, _)| Some(*distance) == least)
        .map(|(_, package)| package)
        .collect()
}

/// Names for a message, cut where a big workspace would fill the screen.
pub(super) fn listed<'a>(names: impl Iterator<Item = &'a str>) -> String {
    const SHOWN: usize = 20;
    let names: Vec<&str> = names.collect();
    let mut text = names[..names.len().min(SHOWN)].join(", ");
    if names.len() > SHOWN {
        text.push_str(&format!(" and {} more", names.len() - SHOWN));
    }
    text
}

/// Why no test of `package` was built, and what would run some against it.
pub(super) fn no_test_binaries(
    package: &Package,
    packages: &[Package],
    doc: bool,
    dependents: bool,
) -> String {
    let mut ways = vec![];
    if !doc && package.targets.iter().any(|target| target.doctest) {
        ways.push("pass `--doc` to run its documentation tests".to_string());
    }
    if !dependents {
        let users: Vec<String> = dependents_of(&package.name, packages)
            .into_iter()
            .filter(|name| {
                packages
                    .iter()
                    .any(|p| p.name == *name && p.targets.iter().any(|target| target.test))
            })
            .collect();
        if !users.is_empty() {
            ways.push(format!(
                "pass `--dependents` to run the tests of the workspace packages that depend on it ({})",
                listed(users.iter().map(String::as_str))
            ));
        }
    }
    let mut text = format!("`{}` has no test binaries", package.name);
    if !ways.is_empty() {
        text.push_str("; ");
        text.push_str(&ways.join(", or "));
    }
    text
}

/// Whether no test binary can come of a build for `packages`, by what cargo says of their
/// targets: none has tests of its own, and none is named by a selector, which overrides
/// `test = false`. A target behind a feature that is off counts as one that may be built.
pub(super) fn builds_no_tests(packages: &[&Package], selection: &TestSelection) -> bool {
    !packages
        .iter()
        .flat_map(|package| &package.targets)
        .any(|target| target.test || named_by_a_selector(target, selection))
}

#[derive(Deserialize)]
pub(super) struct Dependency {
    pub(super) name: String,
    #[serde(default)]
    pub(super) path: Option<PathBuf>,
}

#[derive(Deserialize)]
pub(super) struct Target {
    pub(super) name: String,
    pub(super) kind: Vec<String>,
    pub(super) src_path: PathBuf,
    #[serde(default)]
    pub(super) edition: String,
    pub(super) test: bool,
    #[serde(default)]
    pub(super) doctest: bool,
    #[serde(default, rename = "required-features")]
    pub(super) required_features: Vec<String>,
}

impl Target {
    pub(super) fn is_production(&self) -> bool {
        matches!(self.test_build_arg(), Some(("--lib" | "--bin", _)))
    }

    pub(super) fn is_lib(&self) -> bool {
        matches!(self.test_build_arg(), Some(("--lib", None)))
    }

    pub(super) fn is_bin(&self) -> bool {
        matches!(self.test_build_arg(), Some(("--bin", Some(_))))
    }

    pub(super) fn is_integration_test(&self) -> bool {
        matches!(self.test_build_arg(), Some(("--test", Some(_))))
    }

    /// The Cargo selector and its optional name. `--lib` selects every package's library.
    pub(super) fn test_build_arg(&self) -> Option<(&'static str, Option<&str>)> {
        match self.kind.first()?.as_str() {
            "lib" | "rlib" | "cdylib" | "dylib" | "staticlib" | "proc-macro" => {
                Some(("--lib", None))
            }
            "bin" => Some(("--bin", Some(&self.name))),
            "example" => Some(("--example", Some(&self.name))),
            "test" => Some(("--test", Some(&self.name))),
            "bench" => Some(("--bench", Some(&self.name))),
            _ => None,
        }
    }
}

/// Whether `--lib`, `--bins` or `--test` ask cargo for the target, with tests or without.
fn named_by_a_selector(target: &Target, selection: &TestSelection) -> bool {
    (selection.lib && target.is_lib())
        || (selection.bins && target.is_bin())
        || (target.is_integration_test() && selection.integration_tests.contains(&target.name))
}

pub(super) fn target_selected(target: &Target, selection: &TestSelection) -> bool {
    if !selection.has_target_filters() {
        return true;
    }
    named_by_a_selector(target, selection) || selection.targets.contains(&target.name)
}

pub(super) fn artifact_target_selected(
    name: &str,
    kind: &[String],
    selection: &TestSelection,
) -> bool {
    if !selection.has_target_filters() {
        return true;
    }
    let first = kind.first().map(String::as_str);
    let is_lib = matches!(
        first,
        Some("lib" | "rlib" | "cdylib" | "dylib" | "staticlib" | "proc-macro")
    );
    let is_bin = first == Some("bin");
    let is_test = first == Some("test");
    (selection.lib && is_lib)
        || (selection.bins && is_bin)
        || (is_test && selection.integration_tests.iter().any(|t| t == name))
        || selection.targets.iter().any(|t| t == name)
}

/// Validates requested target selectors against Cargo metadata before building, so
/// misspelled or absent targets fail immediately rather than after a full compile.
pub(super) fn validate_target_selection(
    packages: &[&Package],
    selection: &TestSelection,
) -> Result<()> {
    let all_targets: Vec<&Target> = packages.iter().flat_map(|p| &p.targets).collect();
    if selection.lib && !all_targets.iter().any(|t| t.is_lib()) {
        bail!(
            "no tests matched: `--lib` was requested, but no selected package has a library target"
        );
    }
    if selection.bins && !all_targets.iter().any(|t| t.is_bin()) {
        bail!(
            "no tests matched: `--bins` was requested, but no selected package has a binary target"
        );
    }
    for name in &selection.integration_tests {
        if !all_targets
            .iter()
            .any(|t| t.is_integration_test() && t.name == *name)
        {
            bail!(
                "no tests matched: `--test {name}` matched no integration test target in the selected packages"
            );
        }
    }
    for name in &selection.targets {
        if !all_targets.iter().any(|t| t.test && t.name == *name) {
            let hint = if let Some(non_test) =
                all_targets.iter().find(|t| !t.test && t.name == *name)
            {
                let kind = non_test
                    .kind
                    .first()
                    .map(String::as_str)
                    .unwrap_or("target");
                format!(
                    " (hint: `{name}` exists as a `{kind}` target with `test = false`; set `test = true` on it in Cargo.toml to run it as a test target)"
                )
            } else {
                let lib_name = name.replace('-', "_");
                all_targets
                    .iter()
                    .find(|t| t.test && t.is_lib() && t.name == lib_name)
                    .map(|_| {
                        format!(
                            " (hint: pass `--lib` or `--test-target {lib_name}` for the library target)"
                        )
                    })
                    .unwrap_or_default()
            };
            bail!(
                "no tests matched: `--test-target {name}` matched no test target in the selected packages{hint}"
            );
        }
    }
    Ok(())
}

/// Verifies after `cargo test --no-run` that every explicitly requested `--test` or
/// `--test-target` actually produced a built test binary (catching targets dropped due to
/// missing `required-features`).
pub(super) fn validate_built_targets(
    packages: &[&Package],
    selection: &TestSelection,
    built: &[(String, PathBuf, String, Vec<String>)],
) -> Result<()> {
    for name in &selection.integration_tests {
        let was_built = built.iter().any(|(target_name, _, _, kind)| {
            target_name == name && kind.first().map(String::as_str) == Some("test")
        });
        if !was_built {
            let req = packages
                .iter()
                .flat_map(|p| &p.targets)
                .find(|t| t.is_integration_test() && t.name == *name)
                .filter(|t| !t.required_features.is_empty())
                .map(|t| format!(" (requires feature(s): {})", t.required_features.join(", ")))
                .unwrap_or_default();
            bail!(
                "no tests matched: explicitly requested integration test `--test {name}` was not built{req}"
            );
        }
    }
    for name in &selection.targets {
        let was_built = built
            .iter()
            .any(|(target_name, _, _, _)| target_name == name);
        if !was_built {
            let req = packages
                .iter()
                .flat_map(|p| &p.targets)
                .find(|t| t.test && t.name == *name)
                .filter(|t| !t.required_features.is_empty())
                .map(|t| format!(" (requires feature(s): {})", t.required_features.join(", ")))
                .unwrap_or_default();
            bail!(
                "no tests matched: explicitly requested test target `--test-target {name}` was not built{req}"
            );
        }
    }
    Ok(())
}

/// Builds actionable hints when test selection matched zero tests.
pub(super) fn no_tests_matched_hint(
    packages: &[&Package],
    selection: &TestSelection,
    empty_bin_targets: &[(String, String)],
    discovered_tests: &[String],
) -> String {
    let mut hints = Vec::new();
    for (owner, bin_name) in empty_bin_targets {
        if !selection.targets.iter().any(|t| t == bin_name) {
            continue;
        }
        let lib_candidate = bin_name.replace('-', "_");
        if let Some(pkg) = packages.iter().find(|p| p.name == *owner)
            && pkg
                .targets
                .iter()
                .any(|t| t.test && t.is_lib() && t.name == lib_candidate)
        {
            hints.push(format!(
                "\nhint: target `{bin_name}` matched a binary target with no tests; pass `--lib` or `--test-target {lib_candidate}` to run library tests"
            ));
            break;
        }
    }
    if !selection.include.is_empty()
        && selection.filter.is_empty()
        && let Some(pattern) = selection.include.iter().find(|wanted| {
            !discovered_tests.iter().any(|known| known == *wanted)
                && discovered_tests
                    .iter()
                    .any(|known| known.contains(wanted.as_str()))
        })
    {
        hints.push(format!(
            "\nhint: `--include-test` requires exact test names; pass `--test-filter {pattern}` for substring/module matching"
        ));
    }
    hints.concat()
}

/// Select only test targets that Cargo's flags can express without broadening the selection.
pub(super) fn test_build_flags(
    packages: &[&Package],
    selection: &TestSelection,
    workspace: &Path,
    cargo: &CargoConfig,
    virtual_workspace: bool,
) -> Option<Vec<String>> {
    if !selection.has_target_filters() {
        return None;
    }
    let selected = |target: &Target| {
        (target.test || named_by_a_selector(target, selection))
            && target_selected(target, selection)
    };
    let mut selectors = BTreeSet::new();
    for package in packages {
        let enabled_features =
            package.enabled_local_features_in_workspace(workspace, cargo, virtual_workspace);
        for target in package.targets.iter().filter(|t| selected(t)) {
            let selector = target.test_build_arg()?;
            // Cargo skips gated targets in a default build but errors if named explicitly.
            if target
                .required_features
                .iter()
                .any(|feature| !enabled_features.contains(feature.as_str()))
                || selector
                    .1
                    .is_some_and(|name| name.contains(['*', '?', '[']))
            {
                return None;
            }
            selectors.insert(selector);
        }
    }
    // A selector applies to all the chosen packages and can override `test = false`.
    if selectors.is_empty()
        || packages.iter().flat_map(|p| &p.targets).any(|target| {
            !selected(target)
                && target
                    .test_build_arg()
                    .is_some_and(|selector| selectors.contains(&selector))
        })
    {
        return None;
    }
    Some(
        selectors
            .into_iter()
            .map(|(flag, name)| match name {
                Some(name) => format!("{flag}={name}"),
                None => flag.to_owned(),
            })
            .collect(),
    )
}

/// One line of `cargo --message-format=json`.
#[derive(Deserialize)]
pub(super) struct CargoMessage {
    pub(super) reason: String,
    pub(super) package_id: Option<String>,
    pub(super) manifest_path: Option<PathBuf>,
    pub(super) target: Option<ArtifactTarget>,
    pub(super) profile: Option<Profile>,
    pub(super) executable: Option<PathBuf>,
    #[serde(default)]
    pub(super) filenames: Vec<PathBuf>,
    #[serde(default)]
    pub(super) fresh: bool,
    /// The features the target was built with; absent from what is not an artifact.
    pub(super) features: Option<Vec<String>>,
    pub(super) message: Option<Diagnostic>,
}

#[derive(Deserialize)]
pub(super) struct ArtifactTarget {
    pub(super) edition: Option<String>,
    pub(super) name: String,
    pub(super) kind: Vec<String>,
    pub(super) src_path: Option<PathBuf>,
}

#[derive(Deserialize)]
pub(super) struct Profile {
    pub(super) test: bool,
    pub(super) debug_assertions: Option<bool>,
}

#[derive(Deserialize)]
pub(super) struct DiagnosticCode {
    pub(super) code: String,
}

#[derive(Deserialize)]
pub(super) struct Diagnostic {
    pub(super) level: String,
    pub(super) code: Option<DiagnosticCode>,
    pub(super) rendered: Option<String>,
    pub(super) message: Option<String>,
    #[serde(default)]
    pub(super) spans: Vec<DiagnosticSpan>,
    /// The notes and help under the message, each a diagnostic of its own.
    #[serde(default)]
    pub(super) children: Vec<Diagnostic>,
}

impl Diagnostic {
    /// The messages of the notes under this one, and of theirs.
    fn notes(&self) -> Vec<String> {
        let mut notes = vec![];
        for child in &self.children {
            notes.extend(child.message.clone());
            notes.extend(child.notes());
        }
        notes
    }
}

#[derive(Deserialize)]
pub(super) struct DiagnosticSpan {
    pub(super) file_name: String,
    pub(super) byte_start: usize,
    pub(super) line_start: usize,
    pub(super) is_primary: bool,
}

#[derive(Debug, PartialEq, Clone)]
pub(super) struct ErrorSpan {
    pub(super) file: String,
    pub(super) byte_start: usize,
    pub(super) line: usize,
}

/// One compiler error. The primary spans say where it was detected, the secondary ones
/// often point at the cause (for "possibly-uninitialized", at the guard we inserted).
#[derive(Debug, PartialEq)]
pub(super) struct CompileError {
    pub(super) code: Option<String>,
    pub(super) message: String,
    pub(super) primary: Vec<ErrorSpan>,
    pub(super) secondary: Vec<ErrorSpan>,
    /// The messages of the notes and help under the error.
    pub(super) notes: Vec<String>,
    pub(super) rendered: String,
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct BuildOutput {
    /// `(target name, executable, package, target kind)` of the test binaries.
    pub(super) test_binaries: Vec<(String, PathBuf, String, Vec<String>)>,
    pub(super) errors: Vec<CompileError>,
    pub(super) diagnostics: Vec<String>,
    pub(super) build_scripts: Vec<serde_json::Value>,
    pub(super) artifacts: Vec<(PathBuf, Vec<PathBuf>)>,
    pub(super) manifests: BTreeSet<PathBuf>,
    pub(super) compile_settings: BTreeSet<(PathBuf, Option<String>, Vec<String>)>,
    /// The features each root file was built with, as cargo reports them, and whether its
    /// profile has debug assertions.
    pub(super) features: Vec<(PathBuf, Vec<String>, Option<bool>)>,
}

impl BuildOutput {
    /// Use the same diagnostic criteria as the refusal verdict, even when
    /// another target emitted an unrelated error first.
    pub(super) fn refusal_summary(
        &self,
        root: &Path,
        confirmed: Option<&RefusalKey>,
    ) -> Option<String> {
        self.errors
            .iter()
            .filter(|e| refuses(e, Some(root)))
            .find_map(|error| {
                let span = error
                    .primary
                    .iter()
                    .find(|span| in_workspace(&span.file, Some(root)))?;
                if let Some((file, message)) = confirmed
                    && (error.code.is_some() || file != &span.file || message != &error.message)
                {
                    return None;
                }
                let line = error.rendered.lines().next()?.trim();
                Some(format!("{}:{}: {line}", span.file, span.line))
            })
    }
}

/// What a build of changed source came to.
#[derive(Debug, PartialEq)]
pub(super) enum SourceBuild {
    Built,
    /// The compiler refused the code: the change is not a program.
    Refused,
    /// The build ended badly and the compiler said nothing against the code (it was
    /// killed, the disk is full, cargo could not get its lock): this says nothing about
    /// the change. With the end of what was said, for the user.
    Failed(String),
}

/// Crate metadata and crate lookup errors: rustc could not load a crate it was given
/// (an invalid or missing `.rmeta`/`.rlib`, a crate compiled by another compiler).
const CRATE_LOADING: [&str; 6] = ["E0460", "E0461", "E0462", "E0463", "E0514", "E0786"];

/// Whether a compiler error carries a failure of the machine rather than a judgement of
/// the code: an I/O error (rustc embeds the `io::Error`, as in "couldn't read `x`: No
/// such file or directory (os error 2)") or a crate that could not be loaded. Such an
/// error may point at the workspace's code (an `include_bytes!`, a `use`) and still say
/// nothing against it.
///
/// The two ways to misread a failed build are not alike. Taking a failure of the
/// machine for a refusal makes the mutant unviable: it is checkpointed and the run may
/// exit 0 having evaluated nothing. Taking a refusal for a failure only counts a failed
/// build, so the run exits 3 and the user looks. So the error shapes that carry I/O or
/// crate-loading failures are excluded, even though a few of them may be caused by the
/// change (a mutated path in `include_str!`).
///
/// Only what rustc said is read (the message and the notes under it), not what it
/// rendered: that quotes the source the error points at, which may hold the same words.
pub(super) fn is_infrastructure(error: &CompileError) -> bool {
    std::iter::once(&error.message)
        .chain(&error.notes)
        .any(|said| said.contains("(os error "))
        || error
            .code
            .as_deref()
            .is_some_and(|code| CRATE_LOADING.contains(&code))
}

/// Whether a primary span is in a file of the workspace whose root is `root`: rustc
/// names the workspace's files relative to its root, and others (the standard library,
/// a registry, a file included by an absolute path) by absolute paths; `<...>` names
/// are macro expansions and command-line sources. An absolute name counts when it is
/// under the root, both canonicalised (a file the work copy reaches through
/// `CARGO_MANIFEST_DIR`).
fn in_workspace(file: &str, root: Option<&Path>) -> bool {
    if file.starts_with('<') {
        return false;
    }
    let path = Path::new(file);
    if path.is_relative() {
        return true;
    }
    let Some(root) = root else {
        return false;
    };
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    canonical(path).starts_with(canonical(root))
}

/// What a finished build of changed source came to. The compiler refused the code if
/// one of its errors is at the workspace's code (`root` is the workspace root of the
/// work copy) and none of its errors is a failure of the machine ([`is_infrastructure`]). Such an
/// error may show in another file than the one changed (a consumer of a constant the
/// change broke), and may have no code (a borrow-checker or format-string error). An
/// error with no span, or only spans outside the workspace, says nothing against the
/// code: the linker, a full disk while writing an output, a summary.
pub(super) fn source_build(output: &std::process::Output, root: Option<&Path>) -> SourceBuild {
    if output.status.success() {
        return SourceBuild::Built;
    }
    let parsed = parse_build_output(&String::from_utf8_lossy(&output.stdout), &[]);
    // A failure of the machine among the errors leaves the others unexplained: a macro
    // that could not reach what it needs reports that, and the code that wanted what the
    // macro did not generate is then refused with an ordinary error code.
    // (An error with an ordinary code that quotes such words is a judgement of the code.)
    let machine = |error: &CompileError| {
        is_infrastructure(error)
            && error
                .code
                .as_deref()
                .is_none_or(|code| CRATE_LOADING.contains(&code))
    };
    if !parsed.errors.iter().any(machine) && parsed.errors.iter().any(|error| refuses(error, root))
    {
        return SourceBuild::Refused;
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let last: Vec<&str> = said.lines().rev().take(3).collect();
    let mut last: Vec<&str> = last.into_iter().rev().collect();
    if let Some(first) = parsed.diagnostics.first() {
        last.insert(0, first.lines().next().unwrap_or_default());
    }
    SourceBuild::Failed(format!("{} ({})", last.join(" / "), output.status))
}

/// Whether an error is a judgement of the workspace's code: at it, and not a failure of
/// the machine.
fn refuses(error: &CompileError, root: Option<&Path>) -> bool {
    !is_infrastructure(error)
        && error
            .primary
            .iter()
            .any(|span| in_workspace(&span.file, root))
}

/// An error at the workspace's code as one is told from another: the file it points at
/// and what it says.
pub(super) type RefusalKey = (String, String);

/// The errors without a rustc error code that a refusal rests on; `None` for a build that
/// was not refused, or whose errors at the workspace's code all have a code. One error
/// without a code is enough to ask: a macro that fails for its environment may leave
/// errors with a code behind it (a derive that gave no `impl`, a name it did not define).
///
/// rustc gives a code to nearly every judgement of the code; a proc macro cannot give
/// one (it reports through `compile_error!`), and neither can a `macro_rules!` macro. A
/// proc macro that reaches outside the build (an online `sqlx::query!` and its
/// database) reports a failure there at its call in the workspace, as if the code were
/// wrong. Such a refusal says nothing against the change until it is confirmed
/// ([`ChangedSources::build_confirming`]). The few errors that rustc gives without a
/// code (a lifetime, a format string) are confirmed as well: that costs builds, not
/// verdicts.
pub(super) fn uncoded_refusal(
    output: &std::process::Output,
    root: Option<&Path>,
) -> Option<BTreeSet<RefusalKey>> {
    if output.status.success() {
        return None;
    }
    let parsed = parse_build_output(&String::from_utf8_lossy(&output.stdout), &[]);
    let refusing: Vec<&CompileError> = parsed
        .errors
        .iter()
        .filter(|error| refuses(error, root))
        .collect();
    if refusing.iter().all(|error| error.code.is_some()) {
        return None;
    }
    Some(
        refusing
            .iter()
            .filter(|error| error.code.is_none())
            .filter_map(|error| {
                let span = error
                    .primary
                    .iter()
                    .find(|span| in_workspace(&span.file, root))?;
                Some((span.file.clone(), error.message.clone()))
            })
            .collect(),
    )
}

/// One compilation that cargo reported for a build: the root file of its target, what
/// it produced, and whether cargo reused an earlier compilation instead of running the
/// compiler ("fresh").
#[derive(Debug, Clone, PartialEq)]
pub(super) struct BuiltUnit {
    pub(super) root: PathBuf,
    pub(super) outputs: Vec<PathBuf>,
    pub(super) fresh: bool,
}

pub(super) fn built_units(stdout: &str) -> Vec<BuiltUnit> {
    stdout
        .lines()
        .filter_map(|line| {
            let msg = serde_json::from_str::<CargoMessage>(line).ok()?;
            if msg.reason != "compiler-artifact" {
                return None;
            }
            Some(BuiltUnit {
                root: comparable_path(&msg.target?.src_path?),
                outputs: msg.filenames,
                fresh: msg.fresh,
            })
        })
        .collect()
}

/// Whether this line of cargo's output says that something was compiled which cargo does
/// not compile again for a mutant: a build script, or a package whose manifest is not among
/// `repeated` (as [`comparable_path`] has them), those of the mutated package, of what
/// depends on it and of the tests that are run.
pub(super) fn compiled_only_once(line: &str, repeated: &BTreeSet<PathBuf>) -> bool {
    let Ok(message) = serde_json::from_str::<CargoMessage>(line) else {
        return false;
    };
    message.reason == "compiler-artifact"
        && !message.fresh
        && (message
            .target
            .is_some_and(|target| target.kind.iter().any(|kind| kind == "custom-build"))
            || message
                .manifest_path
                .is_some_and(|manifest| !repeated.contains(&comparable_path(&manifest))))
}

/// What deciding whether a build is of the present source needs of the filesystem. A
/// test has its own, with the timestamps of a filesystem that keeps whole seconds.
pub(super) trait SourceDisk {
    fn modified(&self, path: &Path) -> std::io::Result<std::time::SystemTime>;
    fn set_modified(&self, path: &Path, time: std::time::SystemTime) -> std::io::Result<()>;
    /// Whether the compilation that a unit's outputs are of read `file`. True when that
    /// cannot be told.
    fn compiled(&self, unit: &BuiltUnit, file: &Path) -> bool;
}

/// The working copy on disk.
pub(super) struct OnDisk<'a> {
    pub(super) copy: &'a Path,
}

impl SourceDisk for OnDisk<'_> {
    fn modified(&self, path: &Path) -> std::io::Result<std::time::SystemTime> {
        fs::metadata(path)?.modified()
    }

    fn set_modified(&self, path: &Path, time: std::time::SystemTime) -> std::io::Result<()> {
        // The owner of a file may give it any time without the right to write it
        // (futimens), so a read-only file is opened for reading. Windows asks for the
        // right to write attributes.
        #[cfg(unix)]
        let file = fs::File::open(path)?;
        #[cfg(not(unix))]
        let file = fs::OpenOptions::new().write(true).open(path)?;
        file.set_modified(time)
    }

    fn compiled(&self, unit: &BuiltUnit, file: &Path) -> bool {
        let file = comparable_path(file);
        // tmt:ignore the root is among the inputs of its own compilation as well: this only spares reading them
        if unit.root == file {
            return true;
        }
        unit.outputs
            .iter()
            .map(|output| artifact_inputs(output, &unit.root, self.copy))
            .find(|inputs| !inputs.is_empty())
            .is_none_or(|inputs| inputs.contains(&file))
    }
}

/// The steps by which a modification time is moved past a moment, smallest first: a
/// filesystem keeps what it can of the time it is given (nanoseconds, whole seconds on
/// HFS+, two seconds on FAT), and the smallest step that it keeps is the one to take.
const MTIME_STEPS: [std::time::Duration; 6] = [
    std::time::Duration::from_nanos(1),
    std::time::Duration::from_micros(1),
    std::time::Duration::from_millis(1),
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(4),
];

/// Gives `path` a modification time that the filesystem keeps as later than `floor`.
///
/// Cargo recompiles a crate only if one of its sources is *strictly* newer than the
/// start of the crate's last compilation, as the filesystem recorded both. A source
/// written within the same second as that start on a filesystem that keeps seconds, or
/// after the clock was set back, is not newer: cargo ends with success and the old
/// binary.
pub(super) fn advance_past(
    disk: &dyn SourceDisk,
    path: &Path,
    floor: std::time::SystemTime,
) -> std::io::Result<()> {
    if disk.modified(path)? > floor {
        return Ok(());
    }
    for step in MTIME_STEPS {
        disk.set_modified(path, floor + step)?;
        if disk.modified(path)? > floor {
            return Ok(());
        }
    }
    Err(std::io::Error::other(format!(
        "the filesystem keeps no later modification time for {}",
        path.display()
    )))
}

/// The latest moment at which a cargo build of this process is known to have run: no
/// compilation of such a build started after it.
static BUILDS_SEEN_UNTIL: std::sync::Mutex<Option<std::time::SystemTime>> =
    std::sync::Mutex::new(None);

fn builds_seen_until() -> Option<std::time::SystemTime> {
    *BUILDS_SEEN_UNTIL.lock().unwrap_or_else(|e| e.into_inner())
}

/// Never moves back: after the clock is set back, the earlier builds are still there.
fn saw_a_build_at(time: std::time::SystemTime) {
    let mut seen = BUILDS_SEEN_UNTIL.lock().unwrap_or_else(|e| e.into_inner());
    if seen.is_none_or(|until| until < time) {
        *seen = Some(time);
    }
}

/// Records, when it goes, that a build ran until now.
struct BuildSeen;

impl Drop for BuildSeen {
    fn drop(&mut self) {
        saw_a_build_at(std::time::SystemTime::now());
    }
}

/// Called for every file that is written into a working copy: whatever was built
/// before is older than the file from here on, so the next build compiles it. What
/// cannot be done here is found out after the build (`ChangedSources::build`).
pub(super) fn written_after_builds(path: &Path) {
    if let Some(until) = builds_seen_until()
        && let Err(err) = advance_past(
            &OnDisk {
                copy: Path::new(""),
            },
            path,
            until,
        )
    {
        // Not an error: the build after this write finds out whether it compiled the
        // file, and gives no verdict if it did not. Said, so that a run that gives no
        // verdicts for this reason can be told why.
        eprintln!(
            "tmt: warning: cannot move the modification time of {} past the last build ({err}); the next build is checked for having compiled it",
            crate::report::sanitize_inline(&path.display().to_string())
        );
    }
}

/// A build of a mutant that takes this many times the longest build so far has hung.
const BUILD_LIMIT_FACTOR: u32 = 10;
/// No build is stopped sooner than this, however quick the builds so far were.
const BUILD_LIMIT_FLOOR: std::time::Duration = std::time::Duration::from_secs(120);
/// The limit while no build was seen to compile the crate (the baseline build may have
/// been cached entirely): as long as the tests of the baseline are given by default.
const BUILD_LIMIT_UNKNOWN: std::time::Duration = super::runner::DEFAULT_BASELINE_TIMEOUT;

/// How long the build of a mutant may take, from the longest build in which the crate
/// was seen to be compiled. A mutant can make the compiler itself loop (a changed loop
/// condition in a procedural macro runs during expansion), and nothing else bounds that.
pub(super) fn mutant_build_limit(
    longest_rebuild: Option<std::time::Duration>,
) -> std::time::Duration {
    match longest_rebuild {
        Some(longest) => longest
            .saturating_mul(BUILD_LIMIT_FACTOR)
            .max(BUILD_LIMIT_FLOOR),
        None => BUILD_LIMIT_UNKNOWN,
    }
}

/// A build was stopped because it took longer than its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BuildTimedOut(pub(super) std::time::Duration);

impl std::fmt::Display for BuildTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the build was stopped after its limit of {}s",
            self.0.as_secs()
        )
    }
}

impl std::error::Error for BuildTimedOut {}

pub(super) fn build_timed_out(err: &anyhow::Error) -> Option<BuildTimedOut> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<BuildTimedOut>())
        .copied()
}

/// The source files that changed since a build was last seen to compile them, and the
/// builds that have to compile them (formal/tla/SourceRebuild.tla).
///
/// A verdict on a mutant is a statement about the binary that the tests ran. Cargo
/// decides by modification times whether to compile, and reports success either way;
/// only its `fresh` flag says which it was. So a build counts as a build of the changed
/// source only if every unit that compiles a changed file was compiled in it. Otherwise
/// the file is made newer than what cargo compared it with and the build is run once
/// more; if cargo still reuses the old compilation, the build says nothing.
pub(super) struct ChangedSources<'a> {
    disk: &'a dyn SourceDisk,
    /// The changed files, each with the roots of the targets it may belong to and
    /// whether a build has to compile it in one of them at least (`required`).
    pending: RefCell<BTreeMap<PathBuf, (BTreeSet<PathBuf>, bool)>>,
    /// Outputs rebuilt since the last write, including a preceding library build.
    partial: RefCell<BTreeSet<Vec<PathBuf>>>,
    /// The longest build so far in which the mutated target was compiled.
    pub(super) longest_rebuild: std::cell::Cell<Option<std::time::Duration>>,
    /// How long the builds of everything the tests run took together, each of a changed
    /// source, and how many there were.
    rebuilds: std::cell::Cell<(std::time::Duration, u32)>,
    /// The workspace root of the work copy, for errors in files named by absolute path.
    root: Option<PathBuf>,
    /// The errors that a refusal rested on alone and that the code without the change
    /// gave as well: failures of what the build depends on, not confirmed again
    /// (formal/tla/RefusalConfirm.tla).
    environment_errors: RefCell<BTreeSet<RefusalKey>>,
}

impl<'a> ChangedSources<'a> {
    pub(super) fn new(disk: &'a dyn SourceDisk) -> Self {
        Self {
            disk,
            pending: RefCell::default(),
            partial: RefCell::default(),
            longest_rebuild: std::cell::Cell::new(None),
            rebuilds: std::cell::Cell::default(),
            root: None,
            environment_errors: RefCell::default(),
        }
    }

    /// The workspace of the work copy is at `root`.
    pub(super) fn within(mut self, root: &Path) -> Self {
        self.root = Some(root.to_path_buf());
        self
    }

    /// The text of a file that the build compiles has changed. `owners` are the roots
    /// of the targets it belongs to.
    pub(super) fn changed(&self, path: &Path, owners: &BTreeSet<PathBuf>) {
        self.note_change(path, owners, true);
    }

    /// The text of a file that may or may not be compiled has changed: a test file as it
    /// was, whose targets are not known exactly. `owners` are the roots of the targets
    /// that may compile it; a build has to compile it in every unit of theirs that read
    /// it before, and a build in which none read it says nothing against it.
    pub(super) fn changed_where_read(&self, path: &Path, owners: &BTreeSet<PathBuf>) {
        let path = comparable_path(path);
        // A file that is known to be compiled stays so.
        if self
            .pending
            .borrow()
            .get(&path)
            .is_some_and(|(_, required)| *required)
        {
            return;
        }
        self.note_change(&path, owners, false);
    }

    fn note_change(&self, path: &Path, owners: &BTreeSet<PathBuf>, required: bool) {
        self.partial.borrow_mut().clear();
        self.pending.borrow_mut().insert(
            comparable_path(path),
            (
                owners.iter().map(|root| comparable_path(root)).collect(),
                required,
            ),
        );
    }

    /// Writes a file of the working copy and, if that changes its text and the build
    /// compiles it (`built`), remembers that a build has to compile it anew.
    pub(super) fn write(
        &self,
        state: &WorkCopy,
        path: &Path,
        owners: &BTreeSet<PathBuf>,
        built: bool,
        content: &str,
    ) -> Result<()> {
        let differs = fs::read_to_string(path).map_or(true, |on_disk| on_disk != content);
        // Before the write: a write that fails halfway has changed the file too.
        if differs && built {
            self.changed(path, owners);
        }
        state.write(path, content)
    }

    /// A build ended with success after this long: if it compiled the target at `root`
    /// (a root of the targets that are mutated), that is how long such a build takes.
    pub(super) fn timed(&self, stdout: &str, root: &Path, elapsed: std::time::Duration) {
        let root = comparable_path(root);
        let compiled = built_units(stdout)
            .iter()
            .any(|unit| unit.root == root && !unit.fresh);
        if compiled
            && self
                .longest_rebuild
                .get()
                .is_none_or(|longest| longest < elapsed)
        {
            self.longest_rebuild.set(Some(elapsed));
        }
    }

    /// How long a build of a changed source takes, by those that ended so far.
    pub(super) fn mean_rebuild(&self) -> Option<std::time::Duration> {
        let (time, builds) = self.rebuilds.get();
        time.checked_div(builds)
    }

    pub(super) fn build_limit(&self) -> std::time::Duration {
        mutant_build_limit(self.longest_rebuild.get())
    }

    /// The changed files that the build did not compile in every unit they belong to,
    /// each with the outputs of the units that cargo reused. `compiled` are the outputs
    /// of the units that a build was seen to compile since the files were written: the
    /// build adds its own, and a unit among them is not compiled twice.
    fn reused(
        &self,
        stdout: &str,
        compiled: &mut BTreeSet<Vec<PathBuf>>,
    ) -> Vec<(PathBuf, Vec<PathBuf>)> {
        let mut units = built_units(stdout);
        for unit in &mut units {
            if !unit.fresh {
                compiled.insert(unit.outputs.clone());
            } else if compiled.contains(&unit.outputs) {
                unit.fresh = false;
            }
        }
        self.pending
            .borrow()
            .iter()
            .filter_map(|(file, (owners, required))| {
                let of_owners = || units.iter().filter(|unit| owners.contains(&unit.root));
                let compiled = of_owners().any(|unit| !unit.fresh);
                let reused: Vec<&BuiltUnit> = of_owners()
                    .filter(|unit| unit.fresh && self.disk.compiled(unit, file))
                    .collect();
                // No unit of the file at all is no build of it either.
                (*required && !compiled || !reused.is_empty()).then(|| {
                    (
                        file.clone(),
                        reused
                            .iter()
                            .flat_map(|unit| unit.outputs.iter().cloned())
                            .collect(),
                    )
                })
            })
            .collect()
    }

    /// Makes a file newer than the outputs of the compilations that cargo reused for
    /// it: it compared the file with the start of those, which was before their end.
    fn force_newer(&self, file: &Path, outputs: &[PathBuf]) {
        let floor = outputs
            .iter()
            .filter_map(|output| self.disk.modified(output).ok())
            .chain(self.disk.modified(file).ok())
            .max();
        if let Some(floor) = floor {
            saw_a_build_at(floor);
            let _ = advance_past(self.disk, file, floor);
        }
    }

    /// Runs `build` (given its time limit) on the changed source and says what it came
    /// to. `Built` only if every changed file was compiled; a build that cargo answered
    /// from an earlier compilation twice is `Failed`, which no verdict is taken from.
    /// So is a build that was stopped at its limit: it produced no binary, and says
    /// nothing about the tests (it comes without an output).
    ///
    /// `settles`: the build is of everything the tests run (not of the observer alone),
    /// so the files it compiled need no further build.
    pub(super) fn build(
        &self,
        settles: bool,
        build: impl FnMut(std::time::Duration) -> Result<std::process::Output>,
    ) -> Result<(SourceBuild, Option<std::process::Output>)> {
        self.build_units(settles, false, build)
    }

    /// A previous mutant may have left a restored binary source pending.
    /// Only a build including its owner can establish that it was recompiled.
    pub(super) fn can_build_library(&self, root: &Path) -> bool {
        let root = comparable_path(root);
        self.pending
            .borrow()
            .values()
            .all(|(owners, required)| !required || owners.contains(&root))
    }

    /// Unlike an observer build, the library test uses the same source and
    /// compilation units as the full test build immediately following it.
    pub(super) fn build_library(
        &self,
        build: impl FnMut(std::time::Duration) -> Result<std::process::Output>,
    ) -> Result<(SourceBuild, Option<std::process::Output>)> {
        self.build_units(false, true, build)
    }

    fn build_units(
        &self,
        settles: bool,
        library: bool,
        mut build: impl FnMut(std::time::Duration) -> Result<std::process::Output>,
    ) -> Result<(SourceBuild, Option<std::process::Output>)> {
        let mut timed = |limit| {
            let started = std::time::Instant::now();
            let output = build(limit)?;
            if settles {
                let (time, builds) = self.rebuilds.get();
                self.rebuilds
                    .set((time.saturating_add(started.elapsed()), builds + 1));
            }
            Ok(output)
        };
        let mut limited = || match timed(self.build_limit()) {
            Ok(output) => Ok(Ok(output)),
            Err(err) => match (build_timed_out(&err), super::runner::output_kept_open(&err)) {
                (Some(stopped), _) => Ok(Err(SourceBuild::Failed(format!(
                    "{stopped} (ten times the longest build so far, at least two minutes)"
                )))),
                (None, Some(kept)) => Ok(Err(SourceBuild::Failed(kept))),
                (None, None) => Err(err),
            },
        };
        let mut output = match limited()? {
            Ok(output) => output,
            Err(stopped) => return Ok((stopped, None)),
        };
        let mut built = source_build(&output, self.root.as_deref());
        if built == SourceBuild::Built {
            let mut compiled = self.partial.take();
            let reused = self.reused(&String::from_utf8_lossy(&output.stdout), &mut compiled);
            if !reused.is_empty() {
                for (file, outputs) in &reused {
                    self.force_newer(file, outputs);
                }
                output = match limited()? {
                    Ok(output) => output,
                    Err(stopped) => return Ok((stopped, None)),
                };
                built = source_build(&output, self.root.as_deref());
                let again = self.reused(&String::from_utf8_lossy(&output.stdout), &mut compiled);
                if built == SourceBuild::Built && !again.is_empty() {
                    let names: Vec<String> = again
                        .iter()
                        .map(|(file, _)| crate::report::sanitize_inline(&file.to_string_lossy()))
                        .collect();
                    return Ok((
                        SourceBuild::Failed(format!(
                            "cargo reused an earlier compilation although {} had changed (twice, the second time with the file made newer); the binary is not of this source",
                            names.join(", ")
                        )),
                        Some(output),
                    ));
                }
            }
            if library && built == SourceBuild::Built {
                self.partial.replace(compiled);
            }
        }
        if built == SourceBuild::Built && settles {
            self.pending.borrow_mut().clear();
        }
        Ok((built, Some(output)))
    }
}

impl ChangedSources<'_> {
    /// [`ChangedSources::build`], with a refusal that rests only on errors without a
    /// code ([`uncoded_refusal`]) confirmed before it is taken: `without_change` writes
    /// the code as it was and `with_change` the change again. The refusal stands if the
    /// code without the change builds and the change is refused with the same errors
    /// once more. If the code without the change does not build, what the build depends
    /// on failed: `Failed`, no verdict. A second build of the change that comes to
    /// something else is what is returned (`Built`: its binary is the change's), and
    /// other errors without a code than the first time are `Failed`.
    ///
    /// An error that the code without the change gave as well is remembered: a refusal
    /// that rests on it again is `Failed` without another build. An error confirmed to
    /// come from the change is not remembered: a failure outside the build that comes,
    /// goes and comes again between the three builds with the same words is taken for a
    /// refusal of that change, and remembered it would be taken so for every change
    /// after it (formal/tla/RefusalConfirm.tla, `CacheChange`). So each refusal without
    /// a code costs two more builds, and those are rare: rustc gives a code to nearly
    /// every judgement of the code. The files are left with the change or without it;
    /// the caller puts back what it wants.
    pub(super) fn build_confirming(
        &self,
        settles: bool,
        mut build: impl FnMut(std::time::Duration) -> Result<std::process::Output>,
        without_change: &mut dyn FnMut() -> Result<()>,
        with_change: &mut dyn FnMut() -> Result<()>,
        confirmed: &mut Option<RefusalKey>,
    ) -> Result<(SourceBuild, Option<std::process::Output>)> {
        *confirmed = None;
        let (built, output) = self.build(settles, &mut build)?;
        let root = self.root.as_deref();
        let Some(said) = output
            .as_ref()
            .filter(|_| built == SourceBuild::Refused)
            .and_then(|output| uncoded_refusal(output, root))
        else {
            return Ok((built, output));
        };
        let words = said
            .iter()
            .map(|(file, message)| {
                format!(
                    "`{}` at {}",
                    crate::report::sanitize_inline(message),
                    crate::report::sanitize_inline(file)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let environment = |how: &str| {
            SourceBuild::Failed(format!(
                "the compiler gave {words} {how}: a failure of what the build depends on (a proc macro that reaches outside the build?), not of the change"
            ))
        };
        if !self.environment_errors.borrow().is_disjoint(&said) {
            return Ok((environment("also without the change before"), output));
        }
        without_change()?;
        let (unchanged, unchanged_output) = self.build(settles, &mut build)?;
        if unchanged != SourceBuild::Built {
            let again: BTreeSet<RefusalKey> = unchanged_output
                .as_ref()
                .and_then(|output| uncoded_refusal(output, root))
                .unwrap_or_default();
            let shared: Vec<&RefusalKey> = said.intersection(&again).collect();
            if shared.is_empty() {
                return Ok((
                    SourceBuild::Failed(format!(
                        "the compiler gave {words}, and the code without the change did not build either ({}): a failure of what the build depends on, not of the change",
                        match &unchanged {
                            SourceBuild::Failed(why) => why.as_str(),
                            _ => "refused",
                        }
                    )),
                    output,
                ));
            }
            self.environment_errors
                .borrow_mut()
                .extend(shared.into_iter().cloned());
            return Ok((environment("also without the change"), output));
        }
        with_change()?;
        let (again, again_output) = self.build(settles, &mut build)?;
        if again != SourceBuild::Refused {
            return Ok((again, again_output));
        }
        match again_output
            .as_ref()
            .and_then(|output| uncoded_refusal(output, root))
        {
            // Refused by an error with a code this time: a judgement of the change.
            None => Ok((SourceBuild::Refused, again_output)),
            // One error in common is enough: cargo stops the other targets when one
            // fails, and which of them got to say theirs differs from build to build.
            Some(again_said) if !again_said.is_disjoint(&said) => {
                *confirmed = again_said.intersection(&said).next().cloned();
                Ok((SourceBuild::Refused, again_output))
            }
            Some(_) => Ok((
                SourceBuild::Failed(format!(
                    "the compiler gave {words}, and other errors when the change was built again: not a judgement of the change"
                )),
                again_output,
            )),
        }
    }
}

/// The workspace packages that depend on `package`, directly or through others.
pub(super) fn dependents_of(package: &str, packages: &[Package]) -> Vec<String> {
    let dir_by_name: BTreeMap<&str, Option<PathBuf>> = packages
        .iter()
        .map(|p| {
            let dir = p
                .manifest_path
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .map(normalize);
            (p.name.as_str(), dir)
        })
        .collect();
    let mut reverse = BTreeMap::<&str, Vec<&str>>::new();
    for other in packages {
        for dependency in &other.dependencies {
            if let Some(Some(target_dir)) = dir_by_name.get(dependency.name.as_str())
                && dependency.path.as_deref().map(normalize).as_ref() != Some(target_dir)
            {
                // External path or registry dependency sharing a workspace member's name.
                continue;
            }
            reverse
                .entry(&dependency.name)
                .or_default()
                .push(&other.name);
        }
    }
    let mut found = BTreeSet::new();
    let mut frontier = vec![package];
    while let Some(current) = frontier.pop() {
        if let Some(next) = reverse.get(current) {
            for &other in next {
                if other != package && found.insert(other) {
                    frontier.push(other);
                }
            }
        }
    }
    found.into_iter().map(str::to_owned).collect()
}

/// Package ids embed the path, and the build runs in a copy, so compare by name.
/// Ids look like `path+file:///dir#name@1.0.0`, `path+file:///dir/name#1.0.0` or `name 1.0.0 (path+...)`.
pub(super) fn is_package(id: &str, name: &str) -> bool {
    let Some((path, fragment)) = id.split_once('#') else {
        return id.split(' ').next() == Some(name);
    };
    match fragment.split_once('@') {
        Some((explicit, _)) => explicit == name,
        None => path.rsplit('/').next() == Some(name),
    }
}

pub(super) fn parse_build_output(stdout: &str, packages: &[&str]) -> BuildOutput {
    let mut out = BuildOutput::default();
    for line in stdout.lines() {
        let Ok(msg) = serde_json::from_str::<CargoMessage>(line) else {
            continue;
        };
        match msg.reason.as_str() {
            "compiler-artifact" => {
                out.manifests.extend(msg.manifest_path);
                let Some(target) = msg.target else { continue };
                for file in &msg.filenames {
                    out.compile_settings.insert((
                        file.clone(),
                        target.edition.clone(),
                        msg.features.clone().unwrap_or_default(),
                    ));
                }
                if let Some(path) = target.src_path {
                    let root = normalize(&path);
                    if let Some(features) = msg.features {
                        let assertions = msg.profile.as_ref().and_then(|p| p.debug_assertions);
                        out.features.push((root.clone(), features, assertions));
                    }
                    out.artifacts.push((root, msg.filenames));
                }
                if let (Some(exe), Some(profile), Some(id)) =
                    (msg.executable, msg.profile, msg.package_id.as_deref())
                    && profile.test
                    && let Some(package) = packages.iter().find(|name| is_package(id, name))
                {
                    out.test_binaries
                        .push((target.name, exe, package.to_string(), target.kind));
                }
            }
            "build-script-executed" => {
                if let Ok(script) = serde_json::from_str(line) {
                    out.build_scripts.push(script);
                }
            }
            "compiler-message" => {
                let Some(diag) = msg.message else { continue };
                if diag.level != "error" {
                    continue;
                }
                let notes = diag.notes();
                let raw_message = diag.message.unwrap_or_default();
                let rendered = diag.rendered.unwrap_or_else(|| raw_message.clone());
                if !rendered.is_empty() && !out.diagnostics.contains(&rendered) {
                    out.diagnostics.push(rendered.clone());
                }
                let span = |s: &DiagnosticSpan| ErrorSpan {
                    file: s.file_name.clone(),
                    byte_start: s.byte_start,
                    line: s.line_start,
                };
                let error = CompileError {
                    code: diag.code.map(|c| c.code),
                    message: raw_message,
                    primary: diag
                        .spans
                        .iter()
                        .filter(|s| s.is_primary)
                        .map(span)
                        .collect(),
                    secondary: diag
                        .spans
                        .iter()
                        .filter(|s| !s.is_primary)
                        .map(span)
                        .collect(),
                    notes,
                    rendered,
                };
                // "aborting due to N previous errors" and friends carry no location, and the
                // lib is compiled twice (plain and test), which reports everything twice.
                if !error.primary.is_empty() && !out.errors.contains(&error) {
                    out.errors.push(error);
                }
            }
            _ => {}
        }
    }
    out.test_binaries.sort_by(|left, right| {
        (&left.2, &left.3, &left.0, &left.1).cmp(&(&right.2, &right.3, &right.0, &right.1))
    });
    out
}

/// Cargo puts each rustc dep-info file beside an artifact with the crate's stem.
pub(super) fn dependency_file(artifact: &Path) -> Option<String> {
    let stem = artifact.file_stem()?.to_str()?;
    let unprefixed = match artifact.extension().and_then(|ext| ext.to_str()) {
        Some("a" | "so" | "dylib" | "rlib" | "rmeta") => stem.strip_prefix("lib"),
        _ => None,
    };
    unprefixed
        .and_then(|stem| fs::read_to_string(artifact.with_file_name(format!("{stem}.d"))).ok())
        .or_else(|| fs::read_to_string(artifact.with_extension("d")).ok())
}

/// Normalizes a path for cross-platform identity comparisons (dep-info vs Cargo metadata).
/// On Windows, strips verbatim `\\?\` prefixes, unifies separators to `/`, and lowercases
/// a leading drive letter; on Unix, preserves native `\` bytes in filenames.
pub(super) fn comparable_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        comparable_path_windows(path)
    }
    #[cfg(not(windows))]
    {
        normalize(path)
    }
}

#[cfg(any(windows, test))]
pub(super) fn comparable_path_windows(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.into_owned()
    };
    let mut unified = stripped.replace('\\', "/");
    let bytes = unified.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_uppercase() && bytes[1] == b':' {
        let lower = (bytes[0] as char).to_ascii_lowercase();
        unified.replace_range(0..1, &lower.to_string());
    }
    normalize(Path::new(&unified))
}

pub(super) fn dep_inputs(text: &str, copy: &Path) -> BTreeSet<PathBuf> {
    // Rustc writes one empty rule per input. This avoids counting output
    // artifacts and excludes Cargo's transitive, promoted dependency file.
    text.lines()
        .filter_map(|line| line.strip_suffix(':'))
        .map(|name| name.replace("\\ ", " ").replace("\\#", "#"))
        .map(|name| comparable_path(&copy.join(name)))
        .collect()
}

pub(super) fn directory_entries(path: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
}

pub(super) fn same_binary(a: &Path, b: &Path) -> Option<bool> {
    let (a, b) = (fs::File::open(a).ok()?, fs::File::open(b).ok()?);
    let (left, right) = (a.metadata().ok()?, b.metadata().ok()?);
    if !left.is_file() || !right.is_file() || left.len() != right.len() {
        return Some(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if left.ino() == right.ino() && left.dev() == right.dev() {
            return Some(true);
        }
    }
    compare_streams(a, b).ok()
}

pub(super) fn compare_streams(
    a: impl std::io::Read,
    b: impl std::io::Read,
) -> std::io::Result<bool> {
    use std::io::{BufRead, BufReader, ErrorKind};
    const BUFFER_BYTES: usize = 64 * 1024;
    let mut a = BufReader::with_capacity(BUFFER_BYTES, a);
    let mut b = BufReader::with_capacity(BUFFER_BYTES, b);
    loop {
        let left = match a.fill_buf() {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let right = match b.fill_buf() {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let count = left.len().min(right.len());
        if count == 0 {
            return Ok(left.is_empty() && right.is_empty());
        }
        if left[..count] != right[..count] {
            return Ok(false);
        }
        a.consume(count);
        b.consume(count);
    }
}

pub(super) fn artifact_inputs(artifact: &Path, root: &Path, copy: &Path) -> BTreeSet<PathBuf> {
    let root_key = comparable_path(root);
    let read = |binary: &Path| {
        dependency_file(binary)
            .map(|text| dep_inputs(&text, copy))
            .filter(|inputs| inputs.contains(&root_key))
    };
    if let Some(inputs) = read(artifact) {
        return inputs;
    }
    // Cargo exposes binaries linked for integration tests at the top of the
    // profile. Match the actual rustc output beside its private dep-info file.
    let Some((profile, stem)) = artifact
        .parent()
        .zip(artifact.file_stem().and_then(|s| s.to_str()))
    else {
        return BTreeSet::new();
    };
    let crate_stem = stem.replace('-', "_");
    let hashed = format!("{crate_stem}-");
    let old = directory_entries(&profile.join("deps")).filter(|path| {
        path.extension() == artifact.extension()
            && path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|name| name.starts_with(&hashed))
    });
    let mut private_name = std::ffi::OsString::from(crate_stem);
    if let Some(extension) = artifact.extension() {
        private_name.push(".");
        private_name.push(extension);
    }
    let new = directory_entries(&profile.join("build"))
        .flat_map(|package| directory_entries(&package))
        .map(|unit| unit.join("out").join(&private_name));
    // A cached binary can have identical bytes and different inputs. Require
    // the source to be present in every matching compilation.
    old.chain(new)
        .filter_map(|path| {
            let inputs = read(&path)?;
            (same_binary(artifact, &path) == Some(true)).then_some(inputs)
        })
        .reduce(|left, right| left.intersection(&right).cloned().collect())
        .unwrap_or_default()
}

#[derive(Default)]
pub(super) struct BuiltSources {
    pub(super) files: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    /// The features and other settings a root file was built with, build by build (a host
    /// and a target build may differ). A root without an entry was built by a cargo that
    /// did not say, or with flags that may turn features on behind cargo's back.
    pub(super) settings: BTreeMap<PathBuf, Vec<KnownCfg>>,
    /// Roots with a compilation whose dependency list could not be read: what is not among
    /// their files may be compiled all the same.
    unread: BTreeSet<PathBuf>,
}

/// The ranges that every build leaves out: those of one build that lie within a range
/// of each of the others. With no build, nothing is known to be left out.
pub(super) fn left_out_of_all(per_build: &[Vec<(usize, usize)>]) -> Vec<(usize, usize)> {
    let mut all: Vec<(usize, usize)> = per_build
        .iter()
        .flatten()
        .filter(|(from, to)| {
            per_build
                .iter()
                .all(|ranges| ranges.iter().any(|(start, end)| start <= from && to <= end))
        })
        .copied()
        .collect();
    all.sort_unstable();
    all.dedup();
    all
}

/// Whether a cargo configuration file that holds for a build in `dir` speaks of both a
/// `--cfg` flag and a feature (`rustflags = ["--cfg", 'feature="x"']`): read as text, so
/// rather once too often than once too rarely.
pub(super) fn configuration_names_a_feature(dir: &Path, cargo_home: Option<PathBuf>) -> bool {
    configuration_says(dir, cargo_home, |text| {
        text.contains("--cfg") && text.contains("feature")
    })
}

/// Whether a cargo configuration file that holds for a build in `dir` may give the compiler
/// flags that `names` finds.
pub(super) fn configured_flags_name(
    dir: &Path,
    cargo_home: Option<PathBuf>,
    names: impl Fn(&str) -> bool,
) -> bool {
    configuration_says(dir, cargo_home, |text| {
        // A name may be written with escapes (`\u006f`): not looked into, but not trusted.
        text.contains("rustflags") && (names(text) || text.contains("\\u") || text.contains("\\U"))
    })
}

/// Whether flags for the compiler may add to what it says of the target
/// (`--cfg target_os="x"`, with the lint against it allowed).
pub(super) fn adds_target_cfg(flags: &str) -> bool {
    flags.contains("--cfg") && TargetCfg::is_named_in(flags)
}

/// Whether flags for the compiler may decide about debug assertions: by name, or by the
/// optimisation level they follow where cargo passes none.
pub(super) fn names_debug_assertions(flags: &str) -> bool {
    ["debug-assertions", "debug_assertions", "opt-level", "-O"]
        .iter()
        .any(|flag| flags.contains(flag))
}

/// Whether `says` holds for one of the files that cargo reads its configuration from,
/// those they include among them (`include`, from cargo 1.90; an earlier cargo reads less).
fn configuration_says(
    dir: &Path,
    cargo_home: Option<PathBuf>,
    says: impl Fn(&str) -> bool,
) -> bool {
    let home = cargo_home
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")));
    dir.ancestors()
        .map(|dir| dir.join(".cargo"))
        .chain(home)
        .flat_map(|dir| [dir.join("config.toml"), dir.join("config")])
        .any(|file| {
            let mut said = false;
            lint_cap::each_included(&file, 0, &mut |text, _| said |= says(text));
            said
        })
}

/// The description of the target of a build, from the compiler that `dir` selects. `None`
/// where it is not the host's: only artifacts of a build without `--target` lie directly
/// in the profile's directory.
pub(super) fn target_of_build(
    artifacts: &[(PathBuf, Vec<PathBuf>)],
    build_target: &Path,
    dir: &Path,
    git_ceiling: &Path,
) -> Option<TargetCfg> {
    let for_host = |file: &PathBuf| {
        file.strip_prefix(build_target).is_ok_and(|inside| {
            inside
                .components()
                .next()
                .is_some_and(|first| first.as_os_str() == "debug")
        })
    };
    if !artifacts.iter().flat_map(|(_, files)| files).all(for_host) {
        return None;
    }
    let mut command = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()));
    isolate_copy_command(&mut command, git_ceiling);
    command.args(["--print", "cfg"]).current_dir(dir);
    let printed = output_interruptible(&mut command).ok()?;
    if !printed.status.success() {
        return None;
    }
    TargetCfg::parse(&String::from_utf8_lossy(&printed.stdout))
}

/// What of the settings that cargo reports holds for the compiler too.
pub(super) struct Reported {
    /// Nothing but cargo's features turns one on. Where something may, nothing is taken to
    /// be left out of a build.
    pub(super) features: bool,
    pub(super) debug_assertions: bool,
    pub(super) target: Option<TargetCfg>,
}

/// Whether the compiler may be told of features that cargo does not report
/// (`RUSTFLAGS='--cfg feature="x"'`).
pub(super) fn features_from_flags(
    flags: impl IntoIterator<Item = Option<std::ffi::OsString>>,
) -> bool {
    flags.into_iter().flatten().any(|value| {
        // `--cfg feature="x"`, not `-C target-feature=+x`.
        let value = value.to_string_lossy();
        value.contains("cfg") && value.replace("target-feature", "").contains("feature")
    })
}

impl BuiltSources {
    /// The files each root was built from, by its dependency lists.
    pub(super) fn files_of(
        artifacts: &[(PathBuf, Vec<PathBuf>)],
        copy: &Path,
    ) -> BTreeMap<PathBuf, BTreeSet<PathBuf>> {
        Self::files_and_unread(artifacts, copy).0
    }

    /// The same, and the roots of which one of the dependency lists could not be read.
    fn files_and_unread(
        artifacts: &[(PathBuf, Vec<PathBuf>)],
        copy: &Path,
    ) -> (BTreeMap<PathBuf, BTreeSet<PathBuf>>, BTreeSet<PathBuf>) {
        let mut built: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
        let mut unread = BTreeSet::new();
        let copy_key = comparable_path(copy);
        for (root, artifacts) in artifacts {
            let root_key = comparable_path(root);
            if !root_key.starts_with(&copy_key) {
                continue;
            }
            let files = built.entry(root_key.clone()).or_default();
            files.insert(root_key.clone());
            if let Some(inputs) = artifacts
                .iter()
                .map(|file| artifact_inputs(file, root, copy))
                .find(|inputs| !inputs.is_empty())
            {
                files.extend(inputs);
            } else {
                unread.insert(root_key);
            }
        }
        (built, unread)
    }

    /// Whether `root` itself compiled `file` in the baseline build.
    pub(super) fn root_compiles(&self, root: &Path, file: &Path) -> bool {
        self.files
            .get(&comparable_path(root))
            .is_some_and(|files| files.contains(&comparable_path(file)))
    }

    pub(super) fn from_artifacts(
        artifacts: &[(PathBuf, Vec<PathBuf>)],
        features: &[(PathBuf, Vec<String>, Option<bool>)],
        reported: &Reported,
        copy: &Path,
    ) -> Self {
        let mut built = Self::default();
        for (root, features, assertions) in features.iter().filter(|_| reported.features) {
            let set = KnownCfg {
                features: features.iter().cloned().collect(),
                debug_assertions: assertions.filter(|_| reported.debug_assertions),
                target: reported.target.clone(),
            };
            let sets = built.settings.entry(comparable_path(root)).or_default();
            if !sets.contains(&set) {
                sets.push(set);
            }
        }
        (built.files, built.unread) = Self::files_and_unread(artifacts, copy);
        built
    }

    /// The roots that may compile the file: also those of tests that take it in by its
    /// path (`#[path = "../src/shared.rs"] mod shared;`).
    fn roots_of(source: &SourceFile) -> BTreeSet<PathBuf> {
        (source.owners.iter().chain(&source.compiled_by))
            .map(|root| comparable_path(root))
            .collect()
    }

    pub(super) fn contains(&self, source: &SourceFile) -> bool {
        let source_key = comparable_path(&source.path);
        Self::roots_of(source).iter().any(|root| {
            self.files
                .get(root)
                .is_some_and(|files| files.contains(&source_key))
        })
    }

    /// Whether it is known of each of the file's targets if it compiled the file: it was
    /// built, and named the file or all that it read. Of a target that was not built (a
    /// binary without tests) nothing is known. Nor where a target that is not known as one
    /// of the file's names it: a macro may declare its module.
    fn is_known_of_each_target(&self, source: &SourceFile) -> bool {
        let source_key = comparable_path(&source.path);
        let roots = Self::roots_of(source);
        !roots.is_empty()
            && roots.iter().all(|root| {
                self.files
                    .get(root)
                    .is_some_and(|files| files.contains(&source_key) || !self.unread.contains(root))
            })
            && (self.files.iter())
                .all(|(root, files)| roots.contains(root) || !files.contains(&source_key))
    }

    /// The parts of a built file that no build of it compiled: code under a `cfg` that is
    /// off in every build that owns the file. Nothing when one of
    /// those builds did not say its features.
    pub(super) fn left_out(&self, source: &SourceFile) -> Vec<(usize, usize)> {
        self.left_out_of(source, &source.original)
            .unwrap_or_default()
    }

    /// The settings of the builds that compiled the file. `None` when one of them
    /// did not say its features, or one that may have compiled it not what it read.
    pub(super) fn builds_of(&self, source: &SourceFile) -> Option<Vec<&KnownCfg>> {
        let source_key = comparable_path(&source.path);
        let mut builds: Vec<&KnownCfg> = vec![];
        for root_key in Self::roots_of(source) {
            if !self
                .files
                .get(&root_key)
                .is_some_and(|files| files.contains(&source_key))
            {
                if self.unread.contains(&root_key) {
                    return None;
                }
                continue;
            }
            builds.extend(self.settings.get(&root_key)?);
        }
        Some(builds)
    }

    /// The same for another text of the file. `None` when that is not Rust, or a build
    /// did not say its features: nothing is known then.
    pub(super) fn left_out_of(
        &self,
        source: &SourceFile,
        text: &str,
    ) -> Option<Vec<(usize, usize)>> {
        let builds = self.builds_of(source)?;
        let parsed = instrument::parse_source(text).ok()?;
        let per_build: Vec<Vec<(usize, usize)>> = builds
            .iter()
            .map(|features| instrument::inactive_ranges(text, &parsed, features))
            .collect();
        Some(left_out_of_all(&per_build))
    }

    /// Whether two texts of the file are the same program in every build of it: each
    /// build with what it leaves out of either, and the `cfg` attributes it settles as
    /// on, which are no part of what it builds. False when that is not known.
    pub(super) fn same_program(&self, source: &SourceFile, a: &str, b: &str) -> bool {
        let (Some(builds), Ok(parsed_a), Ok(parsed_b)) = (
            self.builds_of(source),
            instrument::parse_source(a),
            instrument::parse_source(b),
        ) else {
            return false;
        };
        let apart = |text: &str, parsed: &syn::File, features: &KnownCfg| {
            let mut ranges = instrument::inactive_ranges(text, parsed, features);
            ranges.extend(instrument::settled_cfg_attributes(text, parsed, features));
            ranges
        };
        !builds.is_empty()
            && builds.iter().all(|features| {
                reverts::same_build(
                    a,
                    &apart(a, &parsed_a, features),
                    b,
                    &apart(b, &parsed_b, features),
                )
            })
    }
}

/// What the build leaves out of the analysed files; each file is looked into once.
pub(super) struct LeftOut<'a> {
    built: &'a BuiltSources,
    ranges: RefCell<BTreeMap<PathBuf, Vec<(usize, usize)>>>,
}

impl<'a> LeftOut<'a> {
    pub(super) fn of(built: &'a BuiltSources) -> Self {
        Self {
            built,
            ranges: RefCell::default(),
        }
    }

    fn under_a_cfg_that_is_off(&self, file: &SourceFile, (from, to): (usize, usize)) -> bool {
        self.ranges
            .borrow_mut()
            .entry(file.path.clone())
            .or_insert_with(|| self.built.left_out(file))
            .iter()
            .any(|(start, end)| *start <= from && to <= *end)
    }

    /// Whether a mutant of this code has nothing to run: with its file changed there, the
    /// build is the same. `--rebuild` does not build such a mutant.
    pub(super) fn has_no_mutant(&self, file: &SourceFile, range: (usize, usize)) -> bool {
        !self.built.contains(file) || self.under_a_cfg_that_is_off(file, range)
    }

    /// Whether code that no test reached is certain to be left out by a `cfg`, and so says
    /// nothing of the tests. Where that is not known it counts as unreached.
    pub(super) fn is_certain(&self, file: &SourceFile, range: (usize, usize)) -> bool {
        self.built.is_known_of_each_target(file) && self.has_no_mutant(file, range)
    }

    /// Why the code is not part of the build, for the report.
    pub(super) fn why(&self, file: &SourceFile) -> String {
        if self.built.contains(file) {
            "under a `cfg` that is off in this build"
        } else {
            "in a file that this build does not compile"
        }
        .to_string()
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(super) struct BuildProgressState {
    pub(super) compiled: usize,
    pub(super) cached: usize,
    pub(super) latest: String,
}

impl BuildProgressState {
    pub(super) fn observe_line(&mut self, line: &str) {
        let Ok(msg) = serde_json::from_str::<CargoMessage>(line) else {
            return;
        };
        if msg.reason == "compiler-artifact"
            && let Some(target) = msg.target
        {
            if msg.fresh {
                self.cached += 1;
            } else {
                self.compiled += 1;
            }
            self.latest = target.name;
        }
    }

    pub(super) fn format_line(&self) -> String {
        let latest = crate::report::sanitize_inline(&self.latest);
        if self.compiled > 0 && self.cached > 0 {
            format!(
                "building: {} compiled ({} cached, latest: {latest})",
                self.compiled, self.cached
            )
        } else if self.compiled > 0 {
            format!("building: {} compiled (latest: {latest})", self.compiled)
        } else if self.cached > 0 {
            format!("building: {} cached (latest: {latest})", self.cached)
        } else {
            "building: compiling...".to_string()
        }
    }
}

const BUILD_PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// `limit`: the build is stopped, with all it started, when it takes longer, and the
/// error is a [`BuildTimedOut`]. `each` is given the lines that cargo prints as they come.
pub(super) fn run_cargo_with_progress(
    command: &mut Command,
    progress: bool,
    limit: Option<std::time::Duration>,
    each: impl FnMut(&str),
) -> Result<std::process::Output> {
    let emit = |line: &str| eprintln!("tmt: {line}");
    run_cargo_watched(
        command,
        progress,
        BUILD_PROGRESS_INTERVAL,
        limit,
        emit,
        each,
    )
}

#[cfg(test)]
pub(super) fn run_cargo_with_progress_interval(
    command: &mut Command,
    progress: bool,
    interval: std::time::Duration,
    limit: Option<std::time::Duration>,
    emit: impl FnMut(&str) + Send,
) -> Result<std::process::Output> {
    run_cargo_watched(command, progress, interval, limit, emit, |_| {})
}

fn run_cargo_watched(
    command: &mut Command,
    progress: bool,
    interval: std::time::Duration,
    limit: Option<std::time::Duration>,
    mut emit: impl FnMut(&str) + Send,
    mut each: impl FnMut(&str),
) -> Result<std::process::Output> {
    crate::interrupt::check()?;
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    super::runner::die_with_parent(command);

    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("running cargo test --no-run")?;
    let started = std::time::Instant::now();
    // Whichever way this ends, no compilation of this build starts after it.
    let _seen = BuildSeen;
    let group = child.id();
    let mut stdout = super::runner::PipeReader::spawn(child.stdout.take());
    let mut stderr = super::runner::PipeReader::spawn(child.stderr.take());
    let mut state = BuildProgressState::default();
    let mut timed_out = false;
    let mut last_line: Option<String> = None;
    let mut last_emit = started;
    let poll_step = interval.min(std::time::Duration::from_millis(50));
    let mut exited: Option<(std::process::ExitStatus, std::time::Instant)> = None;

    // The output can end before the build does (a wrapper that closed it and waits for
    // the compiler), and the build before its output (a process it started in a group
    // of its own keeps it open): the limit holds until the process has ended, and the
    // output is waited for a short while after.
    let status = loop {
        if crate::interrupt::is_interrupted() {
            if exited.is_none() {
                super::runner::stop_for_interrupt(
                    &mut child,
                    group,
                    false,
                    crate::interrupt::INTERRUPT_GRACE,
                );
            }
            return Err(crate::interrupt::Interrupted.into());
        }
        // tmt:ignore at exactly the limit either is right
        if exited.is_none() && !timed_out && limit.is_some_and(|limit| started.elapsed() >= limit) {
            // The whole group: the compiler is what hangs, not cargo.
            timed_out = true;
            super::runner::kill_test_group(group);
        }
        let read = stdout
            .receive(poll_step, |line| {
                let line = String::from_utf8_lossy(line);
                each(&line);
                if progress {
                    state.observe_line(&line);
                }
            })
            .and_then(|()| stderr.receive(std::time::Duration::ZERO, |_| {}));
        if let Err(err) = read {
            if exited.is_none() {
                super::runner::kill_test_group(group);
                let _ = child.wait();
            }
            return Err(err.into());
        }
        if exited.is_none() {
            exited = child
                .try_wait()
                .context("waiting for cargo test --no-run")?
                .map(|status| (status, std::time::Instant::now()));
        }
        if let Some((status, at)) = exited {
            if stdout.ended && stderr.ended {
                break status;
            }
            if at.elapsed() >= super::runner::PIPE_GRACE {
                if let Some(limit) = limit.filter(|_| timed_out) {
                    return Err(BuildTimedOut(limit).into());
                }
                return Err(super::runner::OutputKeptOpen(super::runner::kept_open(
                    "cargo test --no-run",
                    &String::from_utf8_lossy(&stderr.bytes),
                ))
                .into());
            }
            continue;
        }
        if progress && last_emit.elapsed() >= interval {
            let line = state.format_line();
            if last_line.as_deref() == Some(line.as_str()) {
                emit(&format!(
                    "{line} ({}s elapsed)",
                    started.elapsed().as_secs()
                ));
            } else {
                emit(&line);
                last_line = Some(line);
            }
            last_emit = std::time::Instant::now();
        }
    };
    if let Some(limit) = limit.filter(|_| timed_out) {
        return Err(BuildTimedOut(limit).into());
    }
    Ok(std::process::Output {
        status,
        stdout: stdout.bytes,
        stderr: stderr.bytes,
    })
}

pub(super) fn cargo_metadata(dir: &Path, cargo: &CargoConfig) -> Result<Metadata> {
    let mut cmd = Command::new("cargo");
    cmd.args(["metadata", "--no-deps", "--format-version", "1"])
        .args(cargo.flags())
        .current_dir(dir);
    let output = super::runner::output_interruptible(&mut cmd).context("running cargo metadata")?;
    if !output.status.success() {
        bail!(
            "cargo metadata failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    serde_json::from_slice(&output.stdout).context("parsing cargo metadata")
}

#[test]
fn partial_build_outputs_count_only_until_the_next_source_change() {
    let disk = OnDisk {
        copy: Path::new("."),
    };
    let changes = ChangedSources::new(&disk);
    let root = PathBuf::from("example/src/lib.rs");
    let owners = BTreeSet::from([root.clone()]);
    let artifact = |file: &str, fresh: bool| {
        serde_json::json!({
            "reason": "compiler-artifact",
            "target": {"name": "example", "kind": ["lib"], "src_path": root},
            "filenames": [file], "fresh": fresh,
        })
        .to_string()
    };
    let output = |json: String| {
        Ok(std::process::Output {
            status: std::process::ExitStatus::default(),
            stdout: json.into_bytes(),
            stderr: vec![],
        })
    };
    for rewrite in [false, true] {
        changes.changed(&root, &owners);
        let partial = changes
            .build_library(|_| output(artifact("unit", false)))
            .unwrap();
        assert_eq!(partial.0, SourceBuild::Built);
        if rewrite {
            changes.changed(&root, &owners);
        }
        let mut calls = 0;
        let result = changes
            .build(true, |_| {
                calls += 1;
                output([artifact("unit", calls == 1), artifact("rlib", calls != 1)].join("\n"))
            })
            .unwrap();
        assert_eq!(result.0, SourceBuild::Built);
        assert_eq!(calls, if rewrite { 2 } else { 1 });
    }
}
