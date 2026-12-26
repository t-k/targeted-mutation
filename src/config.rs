//! Project and workspace configuration file (`tmt.toml`) discovery, parsing,
//! validation, and layered merging with CLI overrides.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::driver::StageExternal;
use crate::output_fixture::Fixture;

/// Maximum allowed size of a configuration file (1 MiB).
pub const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// Candidate config paths checked in each directory (in display order).
pub const CONFIG_CANDIDATES: &[&str] = &["tmt.toml", ".config/tmt.toml", ".cargo/tmt.toml"];

/// The top-level tables of a `tmt.toml` that the tools of the family share, one for each
/// language. This tool reads [`OWN_SECTION`] and leaves the others to their tools.
pub const LANGUAGE_SECTIONS: &[&str] = &[
    "rust", "c", "go", "kotlin", "swift", "python", "ts", "fstar",
];

/// The table with the settings of this tool.
pub const OWN_SECTION: &str = "rust";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputFormat {
    #[default]
    Text,
    Json,
    Jsonl,
    Sarif,
    Markdown,
    MarkdownSummary,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TimeoutRecheck {
    #[default]
    Serial,
    None,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TestTool {
    #[default]
    Cargo,
    Nextest,
}

/// Declarative settings that may appear in `[rust]` of `tmt.toml`, under
/// `[rust.package.<name>]`, or as a CLI override layer. A file without a table for any
/// language has them at its top level and under `[package.<name>]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    // ── Mutation Mode ─────────────────────────────────────────────────────────
    pub exclude_file: Option<Vec<String>>,
    pub rebuild: Option<bool>,
    pub source_only: Option<bool>,
    pub error: Option<Vec<String>>,
    pub literal_operators: Option<bool>,
    pub verify: Option<bool>,
    pub effects: Option<bool>,
    pub effects_budget: Option<u64>,
    pub weakened_tests: Option<crate::weakened_scope::WeakenedTestsMode>,
    pub max_weakened_mutants: Option<usize>,
    pub audit: Option<usize>,
    pub rule: Option<Vec<String>>,
    pub exclude_rule: Option<Vec<String>>,

    // ── Test Execution & Selection ────────────────────────────────────────────
    pub also_test: Option<Vec<String>>,
    pub dependents: Option<bool>,
    pub test_workspace: Option<bool>,
    pub doc: Option<bool>,
    pub test_tool: Option<TestTool>,
    pub nextest_profile: Option<String>,
    pub isolate_tests: Option<bool>,
    pub lib: Option<bool>,
    pub bins: Option<bool>,
    pub test: Option<Vec<String>>,
    pub test_target: Option<Vec<String>>,
    pub test_filter: Option<Vec<String>>,
    pub include_test: Option<Vec<String>>,
    pub exclude_test: Option<Vec<String>>,
    pub include_ignored: Option<bool>,
    pub test_wrapper: Option<PathBuf>,
    pub wrapper_grace: Option<u64>,

    // ── Output & Baselines ────────────────────────────────────────────────────
    pub format: Option<OutputFormat>,
    pub show_unreached: Option<bool>,
    pub quiet: Option<bool>,
    pub baseline: Option<PathBuf>,
    pub ignore_likely_equivalent: Option<bool>,
    pub fail_on_gaps: Option<bool>,

    // ── Performance & Cargo Build ─────────────────────────────────────────────
    pub jobs: Option<u32>,
    pub baseline_jobs: Option<u32>,
    pub baseline_timeout: Option<u64>,
    pub timeout: Option<u64>,
    pub timeout_recheck: Option<TimeoutRecheck>,
    pub checkpoint: Option<bool>,
    pub opt_level: Option<u8>,
    pub features: Option<Vec<String>>,
    pub all_features: Option<bool>,
    pub no_default_features: Option<bool>,
    pub locked: Option<bool>,

    // ── Work Directory & Fixtures ─────────────────────────────────────────────
    pub work_dir: Option<PathBuf>,
    pub all_files: Option<bool>,
    pub git_index: Option<bool>,
    pub copy_fixture: Option<Vec<PathBuf>>,
    pub copy_fixture_exclude: Option<Vec<PathBuf>>,
    pub copy_output_fixture: Option<Vec<String>>,
    pub stage_external: Option<Vec<String>>,
}

/// Parsed representation of a `tmt.toml` file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigFile {
    pub defaults: Settings,
    pub package: BTreeMap<String, Settings>,
    pub layout: Layout,
}

/// Where a `tmt.toml` has the settings of this tool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Layout {
    /// At the top level, with `[package.<name>]`: a file for this tool alone.
    #[default]
    Flat,
    /// In `[rust]` and `[rust.package.<name>]`, beside the tables of other languages.
    Shared,
}

impl Layout {
    /// The section for the package `name`, as the file has to write it.
    fn package_section(self, name: &str) -> String {
        match self {
            Layout::Flat => format!("[package.{name}]"),
            Layout::Shared => format!("[{OWN_SECTION}.package.{name}]"),
        }
    }
}

/// A configuration file loaded from disk together with its path and base directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedConfig {
    pub path: PathBuf,
    pub base_dir: PathBuf,
    pub file: ConfigFile,
}

impl LoadedConfig {
    /// Resolves settings for a single package (or top-level defaults when `package` is `None`)
    /// layered with CLI overrides, returning the validated effective settings.
    ///
    /// A run without a file checks the same things in [`resolve_without_config`].
    pub fn resolve(&self, package: Option<&str>, cli: &Settings) -> Result<Settings> {
        let mut combined = self.file.defaults.clone();
        if let Some(pkg) = package
            && let Some(pkg_settings) = self.file.package.get(pkg)
        {
            combined = combined.overlay(pkg_settings);
        }
        let merged = combined.overlay(cli);
        merged.validate_effective(&format!(
            "effective configuration (from {})",
            self.path.display()
        ))?;
        Ok(merged)
    }

    /// Resolves top-level settings layered with CLI overrides for workspace batch setup,
    /// deferring cross-field prerequisite checks (such as `copy_fixture_exclude` or
    /// `wrapper_grace`) until each workspace member's `[package.<name>]` layer is applied.
    pub fn resolve_workspace_base(&self, cli: &Settings) -> Result<Settings> {
        let merged = self.file.defaults.overlay(cli);
        merged.validate_layer(&format!(
            "workspace configuration (from {})",
            self.path.display()
        ))?;
        Ok(merged)
    }
}

/// The packages of the workspace under analysis: what a `[package.<name>]` section can
/// be about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspacePackages {
    /// The workspace root, canonical.
    pub root: PathBuf,
    /// The name of every member, sorted, whether this run analyses it or not.
    pub names: Vec<String>,
}

/// Asks Cargo for the members of the workspace that `dir` is in. `Ok(None)` where Cargo
/// cannot say (no manifest, a manifest it rejects): the run itself reports that.
///
/// Cargo runs the way the driver runs it, in a process group of its own that a signal
/// to `cargo tmt` stops; the error is then [`crate::interrupt::Interrupted`].
pub fn workspace_packages(dir: &Path) -> anyhow::Result<Option<WorkspacePackages>> {
    #[derive(Deserialize)]
    struct Package {
        name: String,
    }
    #[derive(Deserialize)]
    struct Metadata {
        packages: Vec<Package>,
        workspace_root: PathBuf,
    }
    let mut command = std::process::Command::new("cargo");
    command
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(dir);
    let output = match crate::driver::output_interruptible(&mut command) {
        Ok(output) => output,
        Err(err) if crate::interrupt::is_interrupted_err(&err) => return Err(err),
        Err(_) => return Ok(None),
    };
    if !output.status.success() {
        return Ok(None);
    }
    let Ok(metadata) = serde_json::from_slice::<Metadata>(&output.stdout) else {
        return Ok(None);
    };
    let mut names: Vec<String> = metadata.packages.into_iter().map(|p| p.name).collect();
    names.sort();
    names.dedup();
    let root = fs::canonicalize(&metadata.workspace_root).unwrap_or(metadata.workspace_root);
    Ok(Some(WorkspacePackages { root, names }))
}

/// Cargo treats `-` and `_` alike in many places and people type either; case is the
/// other slip that leaves a name looking right.
pub(crate) fn package_name_key(name: &str) -> String {
    name.replace('-', "_").to_lowercase()
}

impl LoadedConfig {
    /// Checks that every `[package.<name>]` section names a package of the workspace, so
    /// that a misspelt section is not silently a run with defaults.
    ///
    /// A section matches by package name alone (the `@version` of a package spec is not
    /// part of it), and matches a member whether or not this run analyses it.
    ///
    /// - A section that differs from a member's name only by `-`/`_`, by case, or by an
    ///   `@version` suffix is an error wherever the file lies.
    /// - Any other section that matches nothing is an error when the file lies inside
    ///   the workspace. A file above the workspace root or given with `--config` from
    ///   elsewhere may serve several workspaces, so there it is returned as a warning.
    pub fn check_package_sections(&self, workspace: &WorkspacePackages) -> Result<Vec<String>> {
        let base = fs::canonicalize(&self.base_dir).unwrap_or_else(|_| self.base_dir.clone());
        let inside = base.starts_with(&workspace.root);
        let known = workspace.names.join(", ");
        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        for section in self.file.package.keys() {
            if workspace.names.iter().any(|name| name == section) {
                continue;
            }
            let bare = section.split_once('@').map_or(section.as_str(), |(n, _)| n);
            let written = self.file.layout.package_section(section);
            let near = workspace
                .names
                .iter()
                .find(|name| package_name_key(name) == package_name_key(bare));
            match near {
                Some(name) => errors.push(format!(
                    "`{written}` matches no package (did you mean `{}`?)",
                    self.file.layout.package_section(name)
                )),
                None if inside || section.contains('@') => {
                    errors.push(format!("`{written}` matches no package"));
                }
                None => warnings.push(format!(
                    "{}: `{written}` matches no package of this workspace and is ignored (packages of this workspace: {known})",
                    self.path.display()
                )),
            }
        }
        if errors.is_empty() {
            return Ok(warnings);
        }
        bail!(
            "{}: {}; sections are matched by package name, and the packages of this workspace: {known}",
            self.path.display(),
            errors.join("; ")
        )
    }
}

/// Resolves settings when no configuration file was loaded.
pub fn resolve_without_config(cli: &Settings) -> Result<Settings> {
    cli.validate_effective("CLI options")?;
    Ok(cli.clone())
}

/// Resolves CLI-only settings for workspace batch setup when no configuration file was loaded.
pub fn resolve_workspace_base_without_config(cli: &Settings) -> Result<Settings> {
    cli.validate_layer("CLI options")?;
    Ok(cli.clone())
}

/// Loads configuration according to CLI selection (`--config` / `--no-config` / auto-discovery).
pub fn load_for_dir(
    dir: &Path,
    explicit: Option<&Path>,
    no_config: bool,
) -> Result<Option<LoadedConfig>> {
    if no_config {
        return Ok(None);
    }
    if let Some(path) = explicit {
        return load_explicit(path).map(Some);
    }
    discover(dir)
}

/// Loads a configuration file explicitly specified via `--config`.
pub fn load_explicit(path: &Path) -> Result<LoadedConfig> {
    let or_here = |dir: Option<&Path>| {
        dir.filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    };
    let mut base_dir = or_here(path.parent());
    // The same directory as when the file is discovered.
    if CONFIG_CANDIDATES[1..].iter().any(|rel| path.ends_with(rel)) {
        base_dir = or_here(path.parent().and_then(Path::parent));
    }
    read_config(open_regular_config(path)?, path, base_dir)
}

/// Discovers a configuration file starting at `dir` and walking upward to the nearest
/// directory that holds `.git`, that directory included, so that the one file at the top
/// of a repository with several languages is found from a Cargo workspace below it.
/// Outside a repository the walk ends at the nearest workspace root (`Cargo.toml` with
/// `[workspace]`), and where there is none only `dir` itself is searched: a config can
/// set `error` (Rust code compiled into the test build), `work_dir` and `baseline`, so
/// one that happens to lie in a parent directory outside any project boundary is not
/// picked up. For the same reason a file above the root of the Cargo workspace has to be
/// one that nobody but this user (or root) can have written.
pub fn discover(dir: &Path) -> Result<Option<LoadedConfig>> {
    if !dir.exists() {
        return Ok(None);
    }
    let start = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let start_dir = if start.is_file() {
        match start.parent() {
            Some(parent) => parent.to_path_buf(),
            None => return Ok(None),
        }
    } else {
        start
    };

    // First, so that no manifest above the repository is looked at.
    let repository = start_dir.ancestors().find(|dir| dir.join(".git").exists());
    let inside = || {
        start_dir
            .ancestors()
            .take_while(|dir| repository.is_none_or(|top| dir.starts_with(top)))
    };
    let workspace = inside().find(|dir| is_workspace_manifest(&dir.join("Cargo.toml")));
    let boundary = repository.or(workspace).unwrap_or(start_dir.as_path());
    // A package outside of any workspace is one of its own.
    let project_root = workspace
        .or_else(|| inside().find(|dir| dir.join("Cargo.toml").is_file()))
        .unwrap_or(start_dir.as_path());

    let mut current: Option<&Path> = Some(start_dir.as_path());
    while let Some(dir) = current {
        let mut found = Vec::new();
        for rel in CONFIG_CANDIDATES {
            let candidate = dir.join(rel);
            // Not `exists`: a link that leads nowhere is a file that was meant to be read.
            match fs::symlink_metadata(&candidate) {
                Ok(_) => found.push(candidate),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) => {}
                Err(err) => {
                    return Err(err).with_context(|| format!("checking {}", candidate.display()));
                }
            }
        }
        if found.len() > 1 {
            let names = found
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "multiple tmt config files found in {}: {names} (keep only one or pass --config)",
                dir.display()
            );
        }
        if let Some(path) = found.into_iter().next() {
            return load_discovered(dir, &path, project_root)
                .map(Some)
                .with_context(|| {
                    format!(
                        "could not load auto-discovered config {} (pass --no-config to skip discovery or --config <FILE> to select a Rust configuration)",
                        path.display()
                    )
                });
        }
        if dir == boundary {
            break;
        }
        current = dir.parent();
    }
    Ok(None)
}

/// Reads `[package].name` from `dir/Cargo.toml` if present (or from the sole member of a
/// single-member virtual workspace), without invoking `cargo`.
pub fn detect_package_name(dir: &Path) -> Option<String> {
    let text = read_manifest(&dir.join("Cargo.toml"))?;
    let doc: toml_edit::DocumentMut = text.parse().ok()?;
    if let Some(name) = doc
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
    {
        return Some(name.to_owned());
    }
    // Match `driver::select_package` for a single-member virtual workspace.
    let members = doc
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array())?;
    if members.len() == 1
        && let Some(member_rel) = members.get(0).and_then(|v| v.as_str())
        && !member_rel.contains(['*', '?', '['])
    {
        let member_manifest = dir.join(member_rel).join("Cargo.toml");
        let member_text = read_manifest(&member_manifest)?;
        let member_doc: toml_edit::DocumentMut = member_text.parse().ok()?;
        return member_doc
            .get("package")?
            .get("name")?
            .as_str()
            .map(ToOwned::to_owned);
    }
    None
}

/// The text of a `Cargo.toml` that is a regular file or, as for Cargo, a link to one. The
/// other end of a pipe is not waited for.
fn read_manifest(manifest: &Path) -> Option<String> {
    // Where the flag is not known, the check before opening is what there is.
    if !fs::metadata(manifest).ok()?.is_file() {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, crate::open_flags::O_NONBLOCK);
    let file = options.open(manifest).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    std::io::read_to_string(file).ok()
}

fn is_workspace_manifest(manifest: &Path) -> bool {
    let Some(text) = read_manifest(manifest) else {
        return false;
    };
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return false;
    };
    doc.get("workspace").is_some_and(toml_edit::Item::is_table)
}

/// Opens a configuration file without following a link and without waiting for the other
/// end of a pipe, and checks what was opened, not what its name said before.
fn open_regular_config(path: &Path) -> Result<File> {
    let not_regular = || {
        anyhow::anyhow!(
            "config path is not a regular file (symbolic links are not followed): {}",
            path.display()
        )
    };
    // Where the flags are known this is only for the message: opening a link fails there.
    if fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_file()) {
        return Err(not_regular());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use crate::open_flags::{O_NOFOLLOW, O_NONBLOCK};
        use std::os::unix::fs::OpenOptionsExt;

        let flags = O_NONBLOCK | O_NOFOLLOW;
        if flags != 0 {
            options.custom_flags(flags);
        }
    }
    let file = options
        .open(path)
        .with_context(|| format!("reading config file {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("inspecting config file {}", path.display()))?;
    if !metadata.is_file() {
        return Err(not_regular());
    }
    Ok(file)
}

/// Reads the file `path` found in `dir`, a canonical path, or one directory below it.
fn load_discovered(dir: &Path, path: &Path, project_root: &Path) -> Result<LoadedConfig> {
    let file = open_discovered(dir, path)?;
    if dir != project_root && project_root.starts_with(dir) {
        check_not_written_by_others(&file, path, project_root)?;
    }
    read_config(file, path, dir.to_path_buf())
}

/// Opens `path` one name at a time from `dir` on, each in the directory opened before it
/// and none through a link. What is opened is inside `dir` then, whatever is put in the
/// place of a directory meanwhile: there is no second look at the path that could see
/// something else.
#[cfg(unix)]
fn open_discovered(dir: &Path, path: &Path) -> Result<File> {
    let within = path
        .strip_prefix(dir)
        .expect("a candidate lies in the directory it was found in");
    use crate::open_flags::{O_DIRECTORY, O_NOFOLLOW, O_NONBLOCK};
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut opened = File::options()
        .read(true)
        .custom_flags(O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK)
        .open(dir)
        .with_context(|| format!("opening directory {}", dir.display()))?;
    let mut shown = dir.to_path_buf();
    let mut names = within.iter().peekable();
    while let Some(name) = names.next() {
        shown.push(name);
        let is_file = names.peek().is_none();
        let refused = || {
            anyhow::anyhow!(
                "config path is not a {} (symbolic links are not followed): {}",
                if is_file { "regular file" } else { "directory" },
                shown.display()
            )
        };
        let expected = |meta: &fs::Metadata| {
            if is_file {
                meta.is_file()
            } else {
                meta.is_dir()
            }
        };
        // Where the flags are known this is only for the message: opening a link fails there.
        if fs::symlink_metadata(&shown).is_ok_and(|meta| !expected(&meta)) {
            return Err(refused());
        }
        opened = open_in(&opened, name, !is_file)
            .with_context(|| format!("reading config file {}", shown.display()))?;
        let metadata = opened
            .metadata()
            .with_context(|| format!("inspecting config file {}", shown.display()))?;
        if !expected(&metadata) {
            return Err(refused());
        }
    }
    Ok(opened)
}

/// Opens `name`, a single file name, for reading in the directory that `dir` has open. A
/// link is not followed. Require a directory at open time for intermediate components.
#[cfg(unix)]
fn open_in(dir: &File, name: &std::ffi::OsStr, directory: bool) -> std::io::Result<File> {
    use crate::open_flags::{O_CLOEXEC, O_DIRECTORY, O_NOFOLLOW, O_NONBLOCK};
    use std::ffi::{CString, c_char, c_int};
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::ffi::OsStrExt as _;

    unsafe extern "C" {
        fn openat(dir: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
    }
    let name = CString::new(name.as_bytes())?;
    let flags = O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK | if directory { O_DIRECTORY } else { 0 };
    loop {
        // `O_RDONLY` is 0 on every Unix.
        // SAFETY: `name` ends in a NUL and outlives the call, `dir` is open during it, and
        // without `O_CREAT` there is no fourth argument.
        let fd = unsafe { openat(dir.as_raw_fd(), name.as_ptr(), flags) };
        if fd >= 0 {
            // SAFETY: the call above made this descriptor, and nothing else has it.
            return Ok(unsafe { File::from_raw_fd(fd) });
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(not(unix))]
fn open_discovered(dir: &Path, path: &Path) -> Result<File> {
    let file = open_regular_config(path)?;
    let resolved = fs::canonicalize(path)
        .with_context(|| format!("resolving config file {}", path.display()))?;
    if !resolved.starts_with(dir) {
        bail!(
            "config file {} resolves outside {}",
            path.display(),
            dir.display()
        );
    }
    Ok(file)
}

/// Refuses an opened file that another user can have written. Asked of a file above the
/// Cargo workspace: in the workspace everything is code that this run is to execute, while
/// `.git` in a shared directory (`/tmp`) can be anyone's.
#[cfg(unix)]
fn check_not_written_by_others(file: &File, path: &Path, project_root: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = file
        .metadata()
        .with_context(|| format!("inspecting config file {}", path.display()))?;
    let user = crate::open_flags::effective_uid();
    if !only_written_by(user, metadata.uid(), metadata.mode()) {
        bail!(
            "config file {} is above the workspace root {}, and another user can have written it (owner {}, mode {:03o}): it has to belong to you or root, without write permission for group and others (`chmod go-w`)",
            path.display(),
            project_root.display(),
            metadata.uid(),
            metadata.mode() & 0o777
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_not_written_by_others(_: &File, _: &Path, _: &Path) -> Result<()> {
    Ok(())
}

/// Whether a file of `owner` with the permissions `mode` can only have been written by
/// `user` or root.
#[cfg(unix)]
fn only_written_by(user: u32, owner: u32, mode: u32) -> bool {
    (owner == user || owner == 0) && mode & 0o022 == 0
}

fn read_config(file: File, path: &Path, base_dir: PathBuf) -> Result<LoadedConfig> {
    let mut text = String::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("reading config file {}", path.display()))?;
    let text_len = text.len() as u64;
    if text_len > MAX_CONFIG_BYTES {
        bail!(
            "config file {} exceeds maximum size of {} bytes",
            path.display(),
            MAX_CONFIG_BYTES
        );
    }
    let mut file = parse_config(&text, &path.display().to_string())?;
    file.resolve_paths(&base_dir);
    Ok(LoadedConfig {
        path: path.to_path_buf(),
        base_dir,
        file,
    })
}

/// Parses and validates a `tmt.toml` string.
pub fn parse_config(text: &str, source: &str) -> Result<ConfigFile> {
    let text_len = text.len() as u64;
    if text_len > MAX_CONFIG_BYTES {
        bail!("config {source} exceeds maximum size of {MAX_CONFIG_BYTES} bytes");
    }
    validate_text_characters(text, source)?;

    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("parsing TOML in {source}"))?;

    let layout = check_sections(&doc, source)?;
    if layout == Layout::Shared {
        // The other languages' tables are for their tools: valid TOML is all that is
        // asked of them here.
        doc = match doc.remove(OWN_SECTION) {
            Some(own) => as_document(&own).expect("a section is a table"),
            None => toml_edit::DocumentMut::new(),
        };
    }

    let mut package = BTreeMap::new();
    if let Some(pkg_item) = doc.remove("package") {
        let key = match layout {
            Layout::Flat => "package".to_owned(),
            Layout::Shared => format!("{OWN_SECTION}.package"),
        };
        let Some(pkg_table) = pkg_item.as_table_like() else {
            bail!("{source}: `{key}` must be a table of per-package settings");
        };
        for (name, value) in pkg_table.iter() {
            if name.trim().is_empty() {
                bail!("{source}: `[{key}]` entry name must not be empty");
            }
            validate_decoded_string(name, &format!("{source}: `[{key}]` key"))?;
            let section = layout.package_section(name);
            let Some(sub_doc) = as_document(value) else {
                bail!("{source}: `{section}` must be a table");
            };
            let settings: Settings = toml_edit::de::from_document(sub_doc).with_context(|| {
                format!(
                    "parsing {section} in {source} (cargo-tmt v{})",
                    env!("CARGO_PKG_VERSION")
                )
            })?;
            let only_for_all = match layout {
                Layout::Flat => "at the top level of tmt.toml".to_owned(),
                Layout::Shared => format!("in `[{OWN_SECTION}]` of tmt.toml"),
            };
            if settings.format.is_some() {
                bail!("{source} {section}: `format` is only supported {only_for_all}");
            }
            if settings.show_unreached.is_some() {
                bail!("{source} {section}: `show_unreached` is only supported {only_for_all}");
            }
            settings.validate_layer(&format!("{source} {section}"))?;
            package.insert(name.to_owned(), settings);
        }
    }

    let defaults: Settings = toml_edit::de::from_document(doc).with_context(|| {
        let what = match layout {
            Layout::Flat => "top-level settings".to_owned(),
            Layout::Shared => format!("[{OWN_SECTION}]"),
        };
        format!(
            "parsing {what} in {source} (cargo-tmt v{})",
            env!("CARGO_PKG_VERSION")
        )
    })?;
    defaults.validate_layer(&match layout {
        Layout::Flat => source.to_owned(),
        Layout::Shared => format!("{source} [{OWN_SECTION}]"),
    })?;

    Ok(ConfigFile {
        defaults,
        package,
        layout,
    })
}

/// The entries of a table as a document of their own; `None` for what is no table.
fn as_document(item: &toml_edit::Item) -> Option<toml_edit::DocumentMut> {
    let mut document = toml_edit::DocumentMut::new();
    for (key, value) in item.as_table_like()?.iter() {
        document.insert(key, value.clone());
    }
    Some(document)
}

/// Tells the two layouts apart by the table of any language, and checks that the top
/// level has nothing else then. A misspelt section would otherwise be a run with the
/// defaults that nobody notices.
fn check_sections(doc: &toml_edit::DocumentMut, source: &str) -> Result<Layout> {
    let known = LANGUAGE_SECTIONS.join(", ");
    let is_language = |key: &str| LANGUAGE_SECTIONS.contains(&key);
    let quoted = crate::report::quoted;
    for (key, value) in doc.iter() {
        if is_language(key) && !value.is_table_like() {
            bail!("{source}: `{key}` must be a table with the settings for that language");
        }
    }
    let shared = doc.iter().any(|(key, _)| is_language(key));
    for (key, value) in doc.iter() {
        if is_language(key) || (!shared && key == "package") {
            continue;
        }
        if shared && (key == "package" || !value.is_table_like()) {
            bail!(
                "{source}: {} is outside of every section: in a file with a table for a language, the settings of cargo-tmt go into `[{OWN_SECTION}]` and `[{OWN_SECTION}.package.<name>]`",
                quoted(key)
            );
        }
        if value.is_table_like() || value.is_array_of_tables() {
            bail!(
                "{source}: unknown section {} (known sections: {known}; names are case-sensitive, and a newer version of cargo-tmt than v{} may know more)",
                quoted(key),
                env!("CARGO_PKG_VERSION")
            );
        }
    }
    Ok(if shared { Layout::Shared } else { Layout::Flat })
}

fn is_disallowed_bidi(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

fn validate_text_characters(text: &str, source: &str) -> Result<()> {
    for ch in text.chars() {
        if ch == '\0' {
            bail!("{source}: config file must not contain NUL bytes");
        }
        if (ch.is_control() && !matches!(ch, '\n' | '\r' | '\t')) || is_disallowed_bidi(ch) {
            bail!(
                "{source}: config file contains disallowed control character U+{:04X}",
                ch as u32
            );
        }
    }
    Ok(())
}

fn validate_decoded_string(value: &str, context: &str) -> Result<()> {
    for ch in value.chars() {
        if ch == '\0' {
            bail!("{context}: value must be without control characters (found NUL byte)");
        }
        if ch.is_control() || is_disallowed_bidi(ch) {
            bail!(
                "{context}: value must be without control characters (found U+{:04X})",
                ch as u32
            );
        }
    }
    Ok(())
}

fn validate_decoded_path(path: &Path, context: &str) -> Result<()> {
    if let Some(text) = path.to_str() {
        validate_decoded_string(text, context)?;
    }
    Ok(())
}

impl ConfigFile {
    fn resolve_paths(&mut self, base_dir: &Path) {
        self.defaults.resolve_paths(base_dir);
        for pkg in self.package.values_mut() {
            pkg.resolve_paths(base_dir);
        }
    }
}

impl Settings {
    fn resolve_paths(&mut self, base_dir: &Path) {
        if let Some(baseline) = &mut self.baseline
            && baseline.is_relative()
        {
            *baseline = base_dir.join(&*baseline);
        }
        if let Some(work_dir) = &mut self.work_dir
            && work_dir.is_relative()
        {
            *work_dir = base_dir.join(&*work_dir);
        }
    }

    fn validate_decoded_strings(&self, context: &str) -> Result<()> {
        for (field, list) in [
            ("exclude_file", self.exclude_file.as_deref()),
            ("error", self.error.as_deref()),
            ("rule", self.rule.as_deref()),
            ("exclude_rule", self.exclude_rule.as_deref()),
            ("also_test", self.also_test.as_deref()),
            ("test", self.test.as_deref()),
            ("test_target", self.test_target.as_deref()),
            ("test_filter", self.test_filter.as_deref()),
            ("include_test", self.include_test.as_deref()),
            ("exclude_test", self.exclude_test.as_deref()),
            ("features", self.features.as_deref()),
            ("copy_output_fixture", self.copy_output_fixture.as_deref()),
            ("stage_external", self.stage_external.as_deref()),
        ] {
            if let Some(items) = list {
                for item in items {
                    validate_decoded_string(item, &format!("{context}: `{field}`"))?;
                }
            }
        }
        if let Some(profile) = &self.nextest_profile {
            validate_decoded_string(profile, &format!("{context}: `nextest_profile`"))?;
        }
        for (field, path) in [
            ("test_wrapper", self.test_wrapper.as_deref()),
            ("baseline", self.baseline.as_deref()),
            ("work_dir", self.work_dir.as_deref()),
        ] {
            if let Some(p) = path {
                validate_decoded_path(p, &format!("{context}: `{field}`"))?;
            }
        }
        for (field, paths) in [
            ("copy_fixture", self.copy_fixture.as_deref()),
            ("copy_fixture_exclude", self.copy_fixture_exclude.as_deref()),
        ] {
            if let Some(items) = paths {
                for p in items {
                    validate_decoded_path(p, &format!("{context}: `{field}`"))?;
                }
            }
        }
        Ok(())
    }

    /// Validates a single configuration layer (value ranges, syntax, and intra-layer conflicts).
    pub fn validate_layer(&self, context: &str) -> Result<()> {
        self.validate_decoded_strings(context)?;
        if let Some(patterns) = &self.exclude_file {
            for pattern in patterns {
                if pattern.trim().is_empty() {
                    bail!("{context}: `exclude_file` pattern must not be empty");
                }
                if pattern.len() > 4096 {
                    bail!("{context}: `exclude_file` pattern exceeds 4096 bytes");
                }
            }
        }
        for (field, names) in [("rule", &self.rule), ("exclude_rule", &self.exclude_rule)] {
            for name in names.iter().flatten() {
                crate::rules::canonical(name).with_context(|| format!("{context}: `{field}`"))?;
            }
        }
        if self.jobs == Some(0) {
            bail!("{context}: `jobs` must be at least 1");
        }
        if self.baseline_jobs == Some(0) {
            bail!("{context}: `baseline_jobs` must be at least 1");
        }
        if self.baseline_timeout == Some(0) {
            bail!("{context}: `baseline_timeout` must be at least 1");
        }
        if self.timeout == Some(0) {
            bail!("{context}: `timeout` must be at least 1");
        }
        if let Some(opt) = self.opt_level
            && opt > 3
        {
            bail!("{context}: `opt_level` must be between 0 and 3 (got {opt})");
        }
        if let Some(0) = self.max_weakened_mutants {
            bail!("{context}: `max_weakened_mutants` must be at least 1");
        }
        if let Some(fixtures) = &self.copy_output_fixture {
            for spec in fixtures {
                Fixture::from_str(spec).with_context(|| {
                    format!(
                        "{context}: invalid `copy_output_fixture` entry {}",
                        crate::report::code_span(spec)
                    )
                })?;
            }
        }
        if let Some(externals) = &self.stage_external {
            for spec in externals {
                StageExternal::from_str(spec).with_context(|| {
                    format!(
                        "{context}: invalid `stage_external` entry {}",
                        crate::report::code_span(spec)
                    )
                })?;
            }
        }
        if self.rebuild == Some(true) && self.source_only == Some(true) {
            bail!("{context}: `rebuild` and `source_only` cannot both be true");
        }
        if self.source_only == Some(true) && self.audit.is_some() {
            bail!("{context}: `source_only` cannot be combined with `audit`");
        }
        if self.source_only == Some(true) && self.verify == Some(false) {
            bail!("{context}: `source_only` cannot be combined with `verify = false`");
        }
        if self.audit.is_some() && self.verify == Some(false) {
            bail!("{context}: `audit` cannot be combined with `verify = false`");
        }
        if self.all_features == Some(true)
            && (self.features.as_ref().is_some_and(|f| !f.is_empty())
                || self.no_default_features == Some(true))
        {
            bail!(
                "{context}: `all_features` cannot be combined with `features` or `no_default_features`"
            );
        }
        if self.test_tool == Some(TestTool::Cargo) && self.nextest_profile.is_some() {
            bail!("{context}: `nextest_profile` requires `test_tool = \"nextest\"`");
        }
        Ok(())
    }

    /// Overlays `upper` on top of `self`. Upper values replace lower values, and explicit
    /// mode switches in `upper` clear mutually exclusive lower-layer settings.
    pub fn overlay(&self, upper: &Settings) -> Settings {
        let mut out = Settings {
            exclude_file: upper
                .exclude_file
                .clone()
                .or_else(|| self.exclude_file.clone()),
            rebuild: upper.rebuild.or(self.rebuild),
            source_only: upper.source_only.or(self.source_only),
            error: upper.error.clone().or_else(|| self.error.clone()),
            literal_operators: upper.literal_operators.or(self.literal_operators),
            verify: upper.verify.or(self.verify),
            effects: upper.effects.or(self.effects),
            effects_budget: upper.effects_budget.or(self.effects_budget),
            weakened_tests: upper.weakened_tests.or(self.weakened_tests),
            max_weakened_mutants: upper.max_weakened_mutants.or(self.max_weakened_mutants),
            audit: upper.audit.or(self.audit),
            rule: upper.rule.clone().or_else(|| self.rule.clone()),
            exclude_rule: upper
                .exclude_rule
                .clone()
                .or_else(|| self.exclude_rule.clone()),
            also_test: upper.also_test.clone().or_else(|| self.also_test.clone()),
            dependents: upper.dependents.or(self.dependents),
            test_workspace: upper.test_workspace.or(self.test_workspace),
            doc: upper.doc.or(self.doc),
            test_tool: upper.test_tool.or(self.test_tool),
            nextest_profile: upper
                .nextest_profile
                .clone()
                .or_else(|| self.nextest_profile.clone()),
            isolate_tests: upper.isolate_tests.or(self.isolate_tests),
            lib: upper.lib.or(self.lib),
            bins: upper.bins.or(self.bins),
            test: upper.test.clone().or_else(|| self.test.clone()),
            test_target: upper
                .test_target
                .clone()
                .or_else(|| self.test_target.clone()),
            test_filter: upper
                .test_filter
                .clone()
                .or_else(|| self.test_filter.clone()),
            include_test: upper
                .include_test
                .clone()
                .or_else(|| self.include_test.clone()),
            exclude_test: upper
                .exclude_test
                .clone()
                .or_else(|| self.exclude_test.clone()),
            include_ignored: upper.include_ignored.or(self.include_ignored),
            test_wrapper: upper
                .test_wrapper
                .clone()
                .or_else(|| self.test_wrapper.clone()),
            wrapper_grace: upper.wrapper_grace.or(self.wrapper_grace),
            format: upper.format.or(self.format),
            show_unreached: upper.show_unreached.or(self.show_unreached),
            quiet: upper.quiet.or(self.quiet),
            baseline: upper.baseline.clone().or_else(|| self.baseline.clone()),
            ignore_likely_equivalent: upper
                .ignore_likely_equivalent
                .or(self.ignore_likely_equivalent),
            fail_on_gaps: upper.fail_on_gaps.or(self.fail_on_gaps),
            jobs: upper.jobs.or(self.jobs),
            baseline_jobs: upper.baseline_jobs.or(self.baseline_jobs),
            baseline_timeout: upper.baseline_timeout.or(self.baseline_timeout),
            timeout: upper.timeout.or(self.timeout),
            timeout_recheck: upper.timeout_recheck.or(self.timeout_recheck),
            checkpoint: upper.checkpoint.or(self.checkpoint),
            opt_level: upper.opt_level.or(self.opt_level),
            features: upper.features.clone().or_else(|| self.features.clone()),
            all_features: upper.all_features.or(self.all_features),
            no_default_features: upper.no_default_features.or(self.no_default_features),
            locked: upper.locked.or(self.locked),
            work_dir: upper.work_dir.clone().or_else(|| self.work_dir.clone()),
            all_files: upper.all_files.or(self.all_files),
            git_index: upper.git_index.or(self.git_index),
            copy_fixture: upper
                .copy_fixture
                .clone()
                .or_else(|| self.copy_fixture.clone()),
            copy_fixture_exclude: upper
                .copy_fixture_exclude
                .clone()
                .or_else(|| self.copy_fixture_exclude.clone()),
            copy_output_fixture: upper
                .copy_output_fixture
                .clone()
                .or_else(|| self.copy_output_fixture.clone()),
            stage_external: upper
                .stage_external
                .clone()
                .or_else(|| self.stage_external.clone()),
        };

        // Resolve cross-layer mutually exclusive overrides so upper layer wins cleanly.
        if upper.source_only == Some(true) {
            if upper.rebuild.is_none() {
                out.rebuild = Some(false);
            }
            if upper.audit.is_none() {
                out.audit = None;
            }
            if upper.verify.is_none() {
                out.verify = Some(true);
            }
        }
        if upper.rebuild == Some(true) && upper.source_only.is_none() {
            out.source_only = Some(false);
        }
        if upper.audit.is_some() {
            if upper.verify.is_none() {
                out.verify = Some(true);
            }
            if upper.source_only.is_none() {
                out.source_only = Some(false);
            }
        }
        if upper.verify == Some(false) {
            if upper.audit.is_none() {
                out.audit = None;
            }
            if upper.source_only.is_none() {
                out.source_only = Some(false);
            }
        }
        if out.source_only == Some(false) && upper.literal_operators.is_none() {
            out.literal_operators = Some(false);
        }
        if upper.all_features == Some(true) {
            if upper.features.is_none() {
                out.features = None;
            }
            if upper.no_default_features.is_none() {
                out.no_default_features = Some(false);
            }
        }
        if (upper.features.as_ref().is_some_and(|f| !f.is_empty())
            || upper.no_default_features == Some(true))
            && upper.all_features.is_none()
        {
            out.all_features = Some(false);
        }
        if upper.test_tool == Some(TestTool::Cargo) && upper.nextest_profile.is_none() {
            out.nextest_profile = None;
        }
        if upper.copy_fixture.as_ref().is_some_and(Vec::is_empty)
            && upper.copy_fixture_exclude.is_none()
        {
            out.copy_fixture_exclude = None;
        }

        out
    }

    /// Validates the final merged settings after all layers have been combined.
    pub fn validate_effective(&self, context: &str) -> Result<()> {
        self.validate_layer(context)?;
        self.rule_filter()
            .with_context(|| format!("{context}: `rule` and `exclude_rule`"))?;

        let source_only = self.source_only.unwrap_or(false);
        let literal_operators = self.literal_operators.unwrap_or(false);
        let test_tool = self.test_tool.unwrap_or_default();

        if literal_operators && !source_only {
            bail!("{context}: `literal_operators` requires `source_only = true`");
        }
        if self.nextest_profile.is_some() && test_tool != TestTool::Nextest {
            bail!("{context}: `nextest_profile` requires `test_tool = \"nextest\"`");
        }
        if self.wrapper_grace.is_some() && self.test_wrapper.is_none() {
            bail!("{context}: `wrapper_grace` requires `test_wrapper`");
        }
        if self
            .copy_fixture_exclude
            .as_ref()
            .is_some_and(|e| !e.is_empty())
            && self.copy_fixture.as_ref().is_none_or(Vec::is_empty)
        {
            bail!("{context}: `copy_fixture_exclude` requires `copy_fixture`");
        }
        Ok(())
    }

    /// The mutation rules that these settings select.
    pub fn rule_filter(&self) -> Result<crate::rules::RuleFilter> {
        crate::rules::RuleFilter::new(
            self.rule.as_deref().unwrap_or(&[]),
            self.exclude_rule.as_deref().unwrap_or(&[]),
        )
    }

    /// Parses `copy_output_fixture` strings into validated `Fixture` values.
    pub fn parsed_output_fixtures(&self) -> Result<Vec<Fixture>> {
        self.copy_output_fixture
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|s| Fixture::from_str(s))
            .collect()
    }

    /// Parses `stage_external` strings into validated `StageExternal` values.
    pub fn parsed_stage_external(&self) -> Result<Vec<StageExternal>> {
        self.stage_external
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|s| StageExternal::from_str(s))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tmt-config-test-{}-{}-{label}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn config_file_pict_table() {
        let table = include_str!("../tests/data/config-file.pict.tsv");
        let mut lines = table.lines();
        let _header = lines.next().expect("header");

        for (idx, line) in lines.filter(|l| !l.trim().is_empty()).enumerate() {
            let cols: Vec<&str> = line.split('\t').collect();
            assert_eq!(cols.len(), 5, "row {idx}: {line}");
            let (source, pkg_override, cli_override, path_base, validity) =
                (cols[0], cols[1], cols[2], cols[3], cols[4]);

            let root = temp_dir(&format!("pict-{idx}"));
            let pkg_dir = if source == "auto_workspace_parent" {
                write(
                    &root.join("Cargo.toml"),
                    "[workspace]\nmembers = [\"crates/alpha\"]\n",
                );
                let member = root.join("crates/alpha");
                write(
                    &member.join("Cargo.toml"),
                    "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                );
                member
            } else {
                write(
                    &root.join("Cargo.toml"),
                    "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                );
                root.clone()
            };

            let abs_baseline = root.join("abs-baseline.json");
            let mut body = String::new();
            match validity {
                "valid" => {
                    body.push_str("jobs = 4\n");
                    body.push_str("rebuild = true\n");
                    body.push_str("exclude_test = [\"top_skip\"]\n");
                    match path_base {
                        "relative" => body.push_str("baseline = \"base/rel.json\"\n"),
                        "absolute" => {
                            let escaped = abs_baseline.display().to_string().replace('\\', "\\\\");
                            body.push_str(&format!("baseline = \"{escaped}\"\n"));
                        }
                        "absent" => {}
                        other => panic!("unexpected PathBase: {other}"),
                    }
                    match pkg_override {
                        "matching" => {
                            body.push_str(
                                "\n[package.alpha]\njobs = 2\nexclude_test = [\"pkg_skip\"]\n",
                            );
                        }
                        "other_only" => {
                            body.push_str(
                                "\n[package.beta]\njobs = 8\nexclude_test = [\"beta_skip\"]\n",
                            );
                        }
                        "none" => {}
                        other => panic!("unexpected PackageOverride: {other}"),
                    }
                }
                "unknown_key" => body.push_str("no_such_option = true\n"),
                "invalid_value" => body.push_str("jobs = 0\n"),
                "duplicate_candidates" => {
                    body.push_str("jobs = 2\n");
                }
                "missing_explicit" => {}
                other => panic!("unexpected Validity: {other}"),
            }

            let explicit_path = root.join("custom/explicit.toml");
            let mut explicit_arg: Option<PathBuf> = None;
            let mut no_config = false;

            match source {
                "none" => {}
                "disabled" => {
                    write(&root.join("tmt.toml"), "jobs = 9\n");
                    no_config = true;
                }
                "auto_root" | "auto_workspace_parent" => {
                    write(&root.join("tmt.toml"), &body);
                    if validity == "duplicate_candidates" {
                        write(&root.join(".config/tmt.toml"), "jobs = 3\n");
                    }
                }
                "auto_dot_config" => {
                    write(&root.join(".config/tmt.toml"), &body);
                    if validity == "duplicate_candidates" {
                        write(&root.join(".cargo/tmt.toml"), "jobs = 3\n");
                    }
                }
                "auto_dot_cargo" => {
                    write(&root.join(".cargo/tmt.toml"), &body);
                    if validity == "duplicate_candidates" {
                        write(&root.join("tmt.toml"), "jobs = 3\n");
                    }
                }
                "explicit" => {
                    if validity != "missing_explicit" {
                        write(&explicit_path, &body);
                    }
                    explicit_arg = Some(explicit_path.clone());
                }
                other => panic!("unexpected ConfigSource: {other}"),
            }

            let loaded = load_for_dir(&pkg_dir, explicit_arg.as_deref(), no_config);
            if validity != "valid" {
                assert!(
                    loaded.is_err(),
                    "expected error for row {idx} ({line}), got {loaded:?}"
                );
                let _ = fs::remove_dir_all(&root);
                continue;
            }
            let loaded = loaded.unwrap_or_else(|e| panic!("row {idx} ({line}) failed: {e:#}"));
            if matches!(source, "none" | "disabled") {
                assert!(loaded.is_none(), "row {idx}: expected no config");
                let _ = fs::remove_dir_all(&root);
                continue;
            }
            let loaded = loaded.unwrap_or_else(|| panic!("row {idx}: expected config to load"));

            let mut cli = Settings::default();
            match cli_override {
                "none" => {}
                "scalar" => cli.jobs = Some(1),
                "array" => cli.exclude_test = Some(vec!["cli_skip".into()]),
                "conflicting_mode" => cli.source_only = Some(true),
                other => panic!("unexpected CliOverride: {other}"),
            }

            let effective = loaded
                .resolve(Some("alpha"), &cli)
                .unwrap_or_else(|e| panic!("row {idx} ({line}) resolve failed: {e:#}"));

            let expected_jobs = match (cli_override, pkg_override) {
                ("scalar", _) => Some(1),
                (_, "matching") => Some(2),
                _ => Some(4),
            };
            assert_eq!(effective.jobs, expected_jobs, "row {idx}: {line}");

            let expected_exclude = match (cli_override, pkg_override) {
                ("array", _) => Some(vec!["cli_skip".into()]),
                (_, "matching") => Some(vec!["pkg_skip".into()]),
                _ => Some(vec!["top_skip".into()]),
            };
            assert_eq!(
                effective.exclude_test, expected_exclude,
                "row {idx}: {line}"
            );

            if cli_override == "conflicting_mode" {
                assert_eq!(effective.source_only, Some(true), "row {idx}");
                assert_eq!(effective.rebuild, Some(false), "row {idx}");
            } else {
                assert_eq!(effective.rebuild, Some(true), "row {idx}");
            }

            let expected_base = if source == "explicit" {
                root.join("custom")
            } else {
                fs::canonicalize(&root).unwrap()
            };
            match path_base {
                "absent" => assert_eq!(effective.baseline, None, "row {idx}"),
                "relative" => assert_eq!(
                    effective.baseline,
                    Some(expected_base.join("base/rel.json")),
                    "row {idx}: {line}"
                ),
                "absolute" => assert_eq!(effective.baseline, Some(abs_baseline), "row {idx}"),
                _ => unreachable!(),
            }

            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn discovery_stops_at_workspace_and_git_boundaries() {
        let outer = temp_dir("boundary");
        write(&outer.join("tmt.toml"), "jobs = 9\n");

        // Case 1: inner crate declares its own `[workspace]`, so outer tmt.toml must not leak.
        let isolated_ws = outer.join("isolated-ws");
        write(
            &isolated_ws.join("Cargo.toml"),
            "[workspace]\n[package]\nname = \"iso\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        assert!(discover(&isolated_ws).unwrap().is_none());

        // Case 2: inner repo has `.git`, so outer tmt.toml must not leak.
        let inner_git = outer.join("inner-git");
        fs::create_dir_all(inner_git.join(".git")).unwrap();
        write(
            &inner_git.join("Cargo.toml"),
            "[package]\nname = \"gitpkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        assert!(discover(&inner_git).unwrap().is_none());

        // Case 3: nested member inside a workspace without its own tmt.toml stops at workspace root
        // and picks up the workspace root's `.config/tmt.toml`, resolving package-level paths.
        let ws = outer.join("ws");
        write(&ws.join("Cargo.toml"), "[workspace]\nmembers = [\"a\"]\n");
        write(
            &ws.join(".config/tmt.toml"),
            "opt_level = 3\n\n[package.a]\nwork_dir = \"custom-work\"\nbaseline = \"a-base.json\"\n",
        );
        let member = ws.join("a");
        write(
            &member.join("Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        let loaded = discover(&member).unwrap().expect("workspace config");
        let ws_canon = fs::canonicalize(&ws).unwrap();
        assert_eq!(loaded.file.defaults.opt_level, Some(3));
        assert_eq!(loaded.base_dir, ws_canon);
        let eff = loaded.resolve(Some("a"), &Settings::default()).unwrap();
        assert_eq!(eff.work_dir, Some(ws_canon.join("custom-work")));
        assert_eq!(eff.baseline, Some(ws_canon.join("a-base.json")));

        let _ = fs::remove_dir_all(&outer);
    }

    #[test]
    fn discovery_without_a_boundary_stays_in_the_start_directory() {
        const PACKAGE: &str = "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let found = |dir: &Path| {
            discover(dir)
                .unwrap()
                .and_then(|loaded| loaded.file.defaults.jobs)
        };

        // Neither a workspace root nor `.git` above the package: a config in a parent
        // directory (which anyone may have left in a shared temporary directory) is not
        // this project's.
        let outer = temp_dir("no-boundary");
        write(&outer.join("tmt.toml"), "jobs = 9\n");
        let alone = outer.join("mid/alone");
        write(&alone.join("Cargo.toml"), PACKAGE);
        assert_eq!(found(&alone), None);
        write(&outer.join("mid/tmt.toml"), "jobs = 8\n");
        assert_eq!(found(&alone), None);
        // Its own is.
        write(&alone.join(".config/tmt.toml"), "jobs = 7\n");
        assert_eq!(found(&alone), Some(7));
        let _ = fs::remove_dir_all(&outer);

        // With a `.git` above, the walk goes up to it and no further, through the
        // directories between.
        let outer = temp_dir("git-boundary");
        write(&outer.join("tmt.toml"), "jobs = 9\n");
        let repo = outer.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let nested = repo.join("crates/deep");
        write(&nested.join("Cargo.toml"), PACKAGE);
        assert_eq!(found(&nested), None);
        write(&repo.join("tmt.toml"), "jobs = 6\n");
        assert_eq!(found(&nested), Some(6));
        write(&repo.join("crates/tmt.toml"), "jobs = 5\n");
        assert_eq!(found(&nested), Some(5));
        let _ = fs::remove_dir_all(&outer);

        // The same with a workspace root above.
        let outer = temp_dir("workspace-boundary");
        write(&outer.join("tmt.toml"), "jobs = 9\n");
        let ws = outer.join("ws");
        write(
            &ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        );
        let member = ws.join("crates/m");
        write(&member.join("Cargo.toml"), PACKAGE);
        assert_eq!(found(&member), None);
        write(&ws.join("tmt.toml"), "jobs = 4\n");
        assert_eq!(found(&member), Some(4));
        let _ = fs::remove_dir_all(&outer);
    }

    #[test]
    fn package_sections_pict_table() {
        // formal/pict/config_package_sections.pict, with its seed rows.
        let table = include_str!("../tests/data/config_package_sections.pict.tsv");
        let mut lines = table.lines();
        assert_eq!(
            lines.next(),
            Some("section\tconfig_home\tmembers\tother_sections")
        );
        let mut rows = 0;
        for line in lines.filter(|line| !line.trim().is_empty()) {
            rows += 1;
            let cols: Vec<&str> = line.split('\t').collect();
            let [section, config_home, members, other_sections] = cols[..] else {
                panic!("row: {line}");
            };
            // `My-Crate_x` has a dash, an underscore and capitals, so each near miss
            // differs from it in one way only.
            let section_name = match section {
                "exact" => "My-Crate_x",
                "dash_for_underscore" => "My-Crate-x",
                "underscore_for_dash" => "My_Crate_x",
                "other_case" => "my-crate_x",
                "with_version" => "My-Crate_x@0.1.0",
                "unrelated" => "elsewhere",
                other => panic!("section {other}"),
            };
            let mut names = vec!["My-Crate_x".to_string()];
            match members {
                "one" => {}
                "several" => names.extend(["alpha".to_string(), "beta".to_string()]),
                other => panic!("members {other}"),
            }
            let mut toml = format!("[package.\"{section_name}\"]\nrebuild = true\n");
            match other_sections {
                "none" => {}
                "matching" => toml.push_str("[package.My-Crate_x]\njobs = 2\n"),
                other => panic!("other_sections {other}"),
            }
            if section == "exact" && other_sections == "matching" {
                // The same table twice is not TOML.
                toml = "[package.My-Crate_x]\nrebuild = true\njobs = 2\n".into();
            }
            let workspace = WorkspacePackages {
                root: PathBuf::from("/ws"),
                names,
            };
            let base_dir = match config_home {
                "workspace_root" => "/ws",
                "member_dir" => "/ws/crates/m",
                "above_workspace" => "/",
                "elsewhere" => "/shared/ci",
                other => panic!("config_home {other}"),
            };
            let loaded = LoadedConfig {
                path: Path::new(base_dir).join("tmt.toml"),
                base_dir: PathBuf::from(base_dir),
                file: parse_config(&toml, "tmt.toml").unwrap(),
            };
            let inside = matches!(config_home, "workspace_root" | "member_dir");
            let outcome = loaded.check_package_sections(&workspace);
            match (section, inside) {
                ("exact", _) => assert_eq!(outcome.unwrap(), Vec::<String>::new(), "row: {line}"),
                ("unrelated", false) => {
                    // The file may serve several workspaces: said, not refused.
                    let warnings = outcome.unwrap();
                    assert_eq!(warnings.len(), 1, "row: {line}");
                    assert!(
                        warnings[0].contains("`[package.elsewhere]`")
                            && warnings[0].contains("is ignored")
                            && warnings[0].contains("My-Crate_x"),
                        "row: {line}: {warnings:?}"
                    );
                }
                ("unrelated", true) => {
                    let message = format!("{:#}", outcome.unwrap_err());
                    assert!(
                        message.contains("`[package.elsewhere]` matches no package")
                            && message.contains("My-Crate_x")
                            && !message.contains("did you mean"),
                        "row: {line}: {message}"
                    );
                    if members == "several" {
                        assert!(
                            message.contains("My-Crate_x, alpha, beta"),
                            "row: {line}: {message}"
                        );
                    }
                }
                // A near miss is a mistake wherever the file lies.
                _ => {
                    let message = format!("{:#}", outcome.unwrap_err());
                    assert!(
                        message.contains(&format!("`[package.{section_name}]` matches no package"))
                            && message.contains("did you mean `[package.My-Crate_x]`?")
                            && message.contains("tmt.toml"),
                        "row: {line}: {message}"
                    );
                }
            }
        }
        assert_eq!(rows, 25);
    }

    #[test]
    fn package_sections_are_checked_against_every_member_and_each_miss_is_named() {
        let workspace = WorkspacePackages {
            root: PathBuf::from("/ws"),
            names: vec!["core".into(), "my-crate".into()],
        };
        let loaded = |toml: &str| LoadedConfig {
            path: PathBuf::from("/ws/tmt.toml"),
            base_dir: PathBuf::from("/ws"),
            file: parse_config(toml, "tmt.toml").unwrap(),
        };
        // A section for a member that this run does not analyse is in order.
        let all = loaded("[package.core]\njobs = 2\n[package.my-crate]\nrebuild = true\n");
        assert!(all.check_package_sections(&workspace).unwrap().is_empty());
        // No section, nothing to check.
        assert!(
            loaded("jobs = 2\n")
                .check_package_sections(&workspace)
                .unwrap()
                .is_empty()
        );
        // Every miss is in the one message.
        let two = loaded("[package.my_crate]\nrebuild = true\n[package.cor]\njobs = 2\n");
        let message = format!("{:#}", two.check_package_sections(&workspace).unwrap_err());
        assert!(
            message.contains("`[package.my_crate]` matches no package")
                && message.contains("did you mean `[package.my-crate]`?")
                && message.contains("`[package.cor]` matches no package")
                && message.contains("packages of this workspace: core, my-crate"),
            "{message}"
        );
    }

    #[test]
    fn workspace_packages_lists_every_member_or_nothing_without_a_manifest() {
        const PACKAGE: &str = "version = \"0.1.0\"\nedition = \"2021\"\n";
        let root = temp_dir("workspace-packages");
        let ws = root.join("ws");
        write(
            &ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
        );
        for name in ["my-crate", "other"] {
            write(
                &ws.join("crates").join(name).join("Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\n{PACKAGE}"),
            );
            write(&ws.join("crates").join(name).join("src/lib.rs"), "");
        }
        // From a member, the whole workspace is known.
        let found = workspace_packages(&ws.join("crates/other"))
            .unwrap()
            .expect("cargo metadata");
        assert_eq!(found.names, ["my-crate", "other"]);
        assert_eq!(found.root, fs::canonicalize(&ws).unwrap());
        // Where Cargo has nothing to say, the check is left to the run itself.
        let empty = root.join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(workspace_packages(&empty).unwrap().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn size_limit_non_file_and_symlink_boundary_are_enforced() {
        let dir = temp_dir("io-limits");

        // Exact 1 MiB file succeeds; 1 MiB + 1 byte fails.
        let exact = dir.join("exact.toml");
        let pad_exact = "#".repeat(MAX_CONFIG_BYTES as usize);
        write(&exact, &pad_exact);
        assert!(load_explicit(&exact).is_ok());

        let over = dir.join("over.toml");
        let pad_over = "#".repeat(MAX_CONFIG_BYTES as usize + 1);
        write(&over, &pad_over);
        assert!(load_explicit(&over).is_err());

        // Passing a directory as `--config` fails.
        let subdir = dir.join("subdir");
        fs::create_dir_all(&subdir).unwrap();
        assert!(load_explicit(&subdir).is_err());

        // Auto-discovery rejects a symlink resolving outside the discovered directory
        // (both direct file symlink and `.config` directory symlink), and FIFOs never block.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = temp_dir("outside-symlink");
            let secret_cfg = outside.join("outside.toml");
            write(&secret_cfg, "jobs = 2\n");
            let proj = dir.join("proj");
            fs::create_dir_all(&proj).unwrap();
            symlink(&secret_cfg, proj.join("tmt.toml")).unwrap();
            assert!(discover(&proj).is_err());
            // Nor is a link followed for `--config`, and one that leads nowhere is not
            // the same as no file.
            assert!(load_explicit(&proj.join("tmt.toml")).is_err());
            let inside = dir.join("inside-link");
            write(&inside.join("real.toml"), "jobs = 2\n");
            symlink(inside.join("real.toml"), inside.join("tmt.toml")).unwrap();
            assert!(discover(&inside).is_err());
            let dangling = dir.join("dangling-link");
            fs::create_dir_all(&dangling).unwrap();
            symlink(dangling.join("missing"), dangling.join("tmt.toml")).unwrap();
            assert!(discover(&dangling).is_err());

            // `.config` itself symlinked outside the project must also be rejected.
            let proj2 = dir.join("proj2");
            fs::create_dir_all(&proj2).unwrap();
            let outside_cfg_dir = outside.join("cfgdir");
            write(&outside_cfg_dir.join("tmt.toml"), "jobs = 2\n");
            symlink(&outside_cfg_dir, proj2.join(".config")).unwrap();
            let refused = format!("{:#}", discover(&proj2).unwrap_err());
            assert!(refused.contains("not a directory"), "{refused}");

            // FIFO config fails immediately without blocking (both auto-discovered and explicit).
            let fifo_proj = dir.join("fifo-proj");
            fs::create_dir_all(&fifo_proj).unwrap();
            let fifo_path = fifo_proj.join("tmt.toml");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .expect("mkfifo");
            assert!(status.success());
            assert!(discover(&fifo_proj).is_err());
            assert!(load_explicit(&fifo_path).is_err());

            let _ = fs::remove_dir_all(&outside);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// The directory that was opened is the one the file is read from, whatever its name
    /// leads to by then.
    #[cfg(unix)]
    #[test]
    fn a_directory_swapped_for_a_link_does_not_lead_the_open_elsewhere() {
        let dir = temp_dir("swapped");
        write(&dir.join("project/.config/tmt.toml"), "jobs = 1\n");
        write(&dir.join("outside/tmt.toml"), "jobs = 2\n");
        let project = File::open(dir.join("project")).unwrap();
        let config = open_in(&project, ".config".as_ref(), true).unwrap();
        fs::rename(dir.join("project/.config"), dir.join("moved")).unwrap();
        std::os::unix::fs::symlink(dir.join("outside"), dir.join("project/.config")).unwrap();
        let mut text = String::new();
        assert!(open_in(&config, "tmt.toml".as_ref(), true).is_err());
        open_in(&config, "tmt.toml".as_ref(), false)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "jobs = 1\n");
        // Opened anew it is a link, which is not followed, inside the project or out of it.
        assert!(open_in(&project, ".config".as_ref(), true).is_err());
        assert!(open_in(&project, "no\0name".as_ref(), false).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn discovery_refuses_a_replaced_base_directory() {
        let dir = temp_dir("replaced-base");
        let project = dir.join("project");
        let outside = dir.join("outside");
        write(&outside.join(".cargo/tmt.toml"), "jobs = 2\n");
        std::os::unix::fs::symlink(&outside, &project).unwrap();
        assert!(open_discovered(&project, &project.join(".cargo/tmt.toml")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_file_is_only_written_by_its_owner_without_the_bits_for_others() {
        for (owner, mode, expected) in [
            (501, 0o100644, true),
            (501, 0o100600, true),
            (0, 0o100644, true),
            (502, 0o100644, false),
            (501, 0o100664, false),
            (501, 0o100646, false),
            (0, 0o100666, false),
        ] {
            assert_eq!(
                only_written_by(501, owner, mode),
                expected,
                "{owner} {mode:o}"
            );
        }
        assert!(
            !only_written_by(0, 501, 0o100644),
            "root does not take a user's"
        );
    }

    /// Above the workspace a file that others can write is refused; in it, and named with
    /// `--config`, it is read.
    #[cfg(unix)]
    #[test]
    fn a_file_above_the_workspace_that_others_can_write_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        const PACKAGE: &str = "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        for manifest in [PACKAGE.to_owned(), format!("[workspace]\n{PACKAGE}")] {
            for config in ["tmt.toml", ".config/tmt.toml"] {
                let repo = temp_dir("written-by-others");
                fs::create_dir_all(repo.join(".git")).unwrap();
                let krate = repo.join("rust");
                write(&krate.join("Cargo.toml"), &manifest);
                fs::create_dir_all(krate.join("src")).unwrap();
                let above = repo.join(config);
                write(&above, "[rust]\njobs = 2\n");
                let mode = |path: &Path, mode| {
                    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
                };
                for (bits, read) in [(0o644, true), (0o664, false), (0o646, false)] {
                    mode(&above, bits);
                    // Also from a directory of the package, whose root is above it.
                    for from in [&krate, &krate.join("src")] {
                        let found = discover(from);
                        assert_eq!(found.is_ok(), read, "{config} {bits:o}: {found:?}");
                        if let Err(err) = found {
                            let message = format!("{err:#}");
                            assert!(message.contains("another user"), "{message}");
                            assert!(message.contains("--config"), "{message}");
                        }
                    }
                    assert!(load_explicit(&above).is_ok());
                }
                let own = krate.join(config);
                write(&own, "[rust]\njobs = 3\n");
                mode(&own, 0o666);
                let found = discover(&krate).unwrap().expect("the workspace's own file");
                assert_eq!(found.file.defaults.jobs, Some(3));
                let _ = fs::remove_dir_all(&repo);
            }
        }
    }

    #[test]
    fn parse_rejects_dangerous_chars_escaped_controls_and_invalid_values() {
        assert!(parse_config("jobs = 1\0\n", "test").is_err());
        assert!(parse_config("jobs = 1\x07\n", "test").is_err());
        assert!(parse_config("# \u{202E}bidi\njobs = 1\n", "test").is_err());
        assert!(parse_config("# \u{061C}alm\njobs = 1\n", "test").is_err());

        // Exact limit succeeds; 1 byte over fails.
        assert!(parse_config(&"#".repeat(MAX_CONFIG_BYTES as usize), "test").is_ok());
        assert!(parse_config(&"#".repeat(MAX_CONFIG_BYTES as usize + 1), "test").is_err());

        // Valid boundary values succeed.
        let ok = parse_config(
            "opt_level = 3\njobs = 1\nbaseline_jobs = 1\nbaseline_timeout = 1\ntimeout = 1\n",
            "test",
        )
        .unwrap();
        assert_eq!(ok.defaults.opt_level, Some(3));
        assert_eq!(ok.defaults.baseline_timeout, Some(1));

        for bad in [
            "jobs = 0\n",
            "baseline_jobs = 0\n",
            "baseline_timeout = 0\n",
            "timeout = 0\n",
            "opt_level = 4\n",
            "unknown_field = 1\n",
            "rebuild = true\nsource_only = true\n",
            "source_only = true\naudit = 2\n",
            "source_only = true\nverify = false\n",
            "audit = 2\nverify = false\n",
            "all_features = true\nfeatures = [\"a\"]\n",
            "all_features = true\nno_default_features = true\n",
            "test_tool = \"cargo\"\nnextest_profile = \"ci\"\n",
            "copy_output_fixture = [\"missing_equals\"]\n",
            "stage_external = [\"not_parent_relative\"]\n",
            "package = \"not_a_table\"\n",
            "[package]\nfoo = 123\n",
            "[package.foo]\nunknown = true\n",
            "[package.foo]\njobs = 0\n",
            "[package.foo]\nformat = \"json\"\n",
            "[package.foo]\nshow_unreached = true\n",
            // TOML-escaped control / NUL / BiDi characters in values and package keys.
            "exclude_test = [\"bad\\u0000name\"]\n",
            "nextest_profile = \"ci\\u001b[31m\"\n",
            "baseline = \"foo\\u202Ebar.json\"\n",
            "baseline = \"foo\\u061cbar.json\"\n",
            "[package.\"bad\\u0000pkg\"]\njobs = 1\n",
        ] {
            assert!(
                parse_config(bad, "test").is_err(),
                "expected parse_config error for:\n{bad}"
            );
        }
    }

    #[test]
    fn overlay_and_effective_validation_cover_all_mode_switches_and_requirements() {
        let base = parse_config(
            r#"
            all_features = true
            test_tool = "nextest"
            nextest_profile = "ci"
            source_only = true
            literal_operators = true
            exclude_test = ["slow_a", "slow_b"]
            copy_fixture = ["data"]
            copy_fixture_exclude = ["data/tmp"]
            test_wrapper = "scripts/wrap.sh"
            wrapper_grace = 5
            "#,
            "tmt.toml",
        )
        .unwrap()
        .defaults;
        // Base itself is valid as effective settings.
        base.validate_effective("base").unwrap();

        // Explicit `source_only = false` clears inherited `literal_operators`.
        let disable_source = Settings {
            source_only: Some(false),
            ..Settings::default()
        };
        let disabled = base.overlay(&disable_source);
        assert_eq!(disabled.source_only, Some(false));
        assert_eq!(disabled.literal_operators, Some(false));
        disabled.validate_effective("disabled").unwrap();

        // Switching to `audit` clears `source_only` and inherited `literal_operators`.
        let audit_cli = Settings {
            audit: Some(3),
            ..Settings::default()
        };
        let audited = base.overlay(&audit_cli);
        assert_eq!(audited.source_only, Some(false));
        assert_eq!(audited.literal_operators, Some(false));
        audited.validate_effective("audited").unwrap();

        // CLI switches features, test_tool, rebuild, and clears arrays.
        let cli = Settings {
            features: Some(vec!["minimal".into()]),
            test_tool: Some(TestTool::Cargo),
            rebuild: Some(true),
            exclude_test: Some(vec![]),
            copy_fixture: Some(vec![]),
            ..Settings::default()
        };
        let merged = base.overlay(&cli);
        merged.validate_effective("merged").unwrap();
        assert_eq!(merged.all_features, Some(false));
        assert_eq!(merged.features, Some(vec!["minimal".into()]));
        assert_eq!(merged.test_tool, Some(TestTool::Cargo));
        assert_eq!(merged.nextest_profile, None);
        assert_eq!(merged.rebuild, Some(true));
        assert_eq!(merged.source_only, Some(false));
        assert_eq!(merged.literal_operators, Some(false));
        assert_eq!(merged.exclude_test, Some(vec![]));
        assert_eq!(merged.copy_fixture, Some(vec![]));
        assert_eq!(merged.copy_fixture_exclude, None);

        // Effective validation catches missing prerequisites.
        assert!(
            Settings {
                literal_operators: Some(true),
                ..Settings::default()
            }
            .validate_effective("lit")
            .is_err()
        );
        assert!(
            Settings {
                nextest_profile: Some("ci".into()),
                ..Settings::default()
            }
            .validate_effective("nextest")
            .is_err()
        );
        assert!(
            Settings {
                wrapper_grace: Some(5),
                ..Settings::default()
            }
            .validate_effective("grace")
            .is_err()
        );
        assert!(
            Settings {
                copy_fixture_exclude: Some(vec![PathBuf::from("a")]),
                ..Settings::default()
            }
            .validate_effective("exclude")
            .is_err()
        );

        // LoadedConfig::resolve rejects merged settings that fail effective validation.
        let loaded = LoadedConfig {
            path: PathBuf::from("tmt.toml"),
            base_dir: PathBuf::from("."),
            file: parse_config("jobs = 2\n", "tmt.toml").unwrap(),
        };
        assert!(
            loaded
                .resolve(
                    None,
                    &Settings {
                        wrapper_grace: Some(3),
                        ..Settings::default()
                    }
                )
                .is_err()
        );
    }

    #[test]
    fn detect_package_name_reads_manifest_and_single_member_virtual_workspace() {
        let dir = temp_dir("pkg-name");
        write(
            &dir.join("Cargo.toml"),
            "[package]\nname = \"my-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        assert_eq!(detect_package_name(&dir).as_deref(), Some("my-crate"));

        let virt_empty = temp_dir("virt-ws-empty");
        write(
            &virt_empty.join("Cargo.toml"),
            "[workspace]\nmembers = []\n",
        );
        assert_eq!(detect_package_name(&virt_empty), None);

        let virt_single = temp_dir("virt-ws-single");
        write(
            &virt_single.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/only\"]\n",
        );
        write(
            &virt_single.join("crates/only/Cargo.toml"),
            "[package]\nname = \"only-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        assert_eq!(
            detect_package_name(&virt_single).as_deref(),
            Some("only-crate")
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&virt_empty);
        let _ = fs::remove_dir_all(&virt_single);
    }

    #[test]
    fn exclude_file_config_parses_overlays_and_rejects_invalid_values() {
        let cfg = parse_config(
            r#"
exclude_file = ["src/generated.rs", "src/fixtures/**"]

[package.demo]
exclude_file = ["src/sample.rs"]

[package.cleared]
exclude_file = []
"#,
            "tmt.toml",
        )
        .unwrap();
        let loaded = LoadedConfig {
            path: PathBuf::from("tmt.toml"),
            base_dir: PathBuf::from("."),
            file: cfg,
        };
        let top = loaded.resolve(None, &Settings::default()).unwrap();
        assert_eq!(
            top.exclude_file,
            Some(vec!["src/generated.rs".into(), "src/fixtures/**".into()])
        );
        let demo = loaded.resolve(Some("demo"), &Settings::default()).unwrap();
        assert_eq!(demo.exclude_file, Some(vec!["src/sample.rs".into()]));
        let cleared = loaded
            .resolve(Some("cleared"), &Settings::default())
            .unwrap();
        assert_eq!(cleared.exclude_file, Some(vec![]));
        let cli_override = loaded
            .resolve(
                Some("demo"),
                &Settings {
                    exclude_file: Some(vec!["src/cli.rs".into()]),
                    ..Settings::default()
                },
            )
            .unwrap();
        assert_eq!(cli_override.exclude_file, Some(vec!["src/cli.rs".into()]));

        // Empty or control-character patterns are rejected.
        assert!(parse_config("exclude_file = [\"\"]\n", "tmt.toml").is_err());
        assert!(parse_config("exclude_file = [\"   \"]\n", "tmt.toml").is_err());
        assert!(parse_config("exclude_file = [\"src/\\u0000.rs\"]\n", "tmt.toml").is_err());
    }

    #[test]
    fn weakened_tests_layers_across_defaults_package_and_cli() {
        use crate::weakened_scope::WeakenedTestsMode as Mode;
        let cfg = parse_config(
            r#"
weakened_tests = false
max_weakened_mutants = 50

[package.strict]
weakened_tests = true

[package.narrow]
weakened_tests = "changed-fns"
max_weakened_mutants = 120
"#,
            "tmt.toml",
        )
        .unwrap();
        let loaded = LoadedConfig {
            path: PathBuf::from("tmt.toml"),
            base_dir: PathBuf::from("."),
            file: cfg,
        };
        let root = loaded.resolve(None, &Settings::default()).unwrap();
        assert_eq!(root.weakened_tests, Some(Mode::Off));
        assert_eq!(root.max_weakened_mutants, Some(50));

        let strict = loaded
            .resolve(Some("strict"), &Settings::default())
            .unwrap();
        assert_eq!(strict.weakened_tests, Some(Mode::Auto));
        assert_eq!(strict.max_weakened_mutants, Some(50));

        let narrow = loaded
            .resolve(Some("narrow"), &Settings::default())
            .unwrap();
        assert_eq!(narrow.weakened_tests, Some(Mode::ChangedFns));
        assert_eq!(narrow.max_weakened_mutants, Some(120));

        assert_eq!(
            loaded
                .resolve(
                    Some("strict"),
                    &Settings {
                        weakened_tests: Some(Mode::All),
                        max_weakened_mutants: Some(300),
                        ..Settings::default()
                    },
                )
                .unwrap()
                .weakened_tests,
            Some(Mode::All)
        );

        assert!(parse_config("max_weakened_mutants = 0\n", "tmt.toml").is_err());
        assert!(parse_config("weakened_tests = \"bogus\"\n", "tmt.toml").is_err());
    }

    /// Rows generated by `pict formal/pict/config_sections.pict /o:2
    /// /e:formal/pict/config_sections.seed.tsv`.
    #[test]
    fn config_sections_pict_table() {
        let table = include_str!("../tests/data/config_sections.pict.tsv");
        let mut lines = table.lines();
        assert_eq!(lines.next(), Some("Own\tPackage\tSibling\tTopLevel\tToml"));
        let mut rows = 0;
        for line in lines {
            rows += 1;
            let cols: Vec<&str> = line.split('\t').collect();
            let [own, package, sibling, top, toml] = cols[..] else {
                panic!("bad row: {line}");
            };
            let mut text = String::new();
            match top {
                "none" => {}
                "setting" => text.push_str("jobs = 7\n"),
                "unknown_key" => text.push_str("jbos = 7\n"),
                "package" => text.push_str("[package.core]\njobs = 7\n"),
                "unknown_table" => text.push_str("[rsut]\njobs = 7\n"),
                "unknown_tables" => text.push_str("[[java]]\njobs = 7\n"),
                other => panic!("top {other}"),
            }
            // A plain key has to come before the first table.
            let mut tables = String::new();
            match own {
                "none" => {}
                "empty" => tables.push_str("[rust]\n"),
                "settings" => tables.push_str("[rust]\njobs = 2\n"),
                "inline" => text.insert_str(0, "rust = { jobs = 2 }\n"),
                "not_a_table" => text.insert_str(0, "rust = 2\n"),
                "unknown_key" => tables.push_str("[rust]\njbos = 2\n"),
                "wrong_type" => tables.push_str("[rust]\njobs = \"two\"\n"),
                "budget_zero" => tables.push_str("[rust]\neffects_budget = 0\n"),
                "budget_negative" => tables.push_str("[rust]\neffects_budget = -1\n"),
                "bad_value" => tables.push_str("[rust]\njobs = 0\n"),
                other => panic!("own {other}"),
            }
            match package {
                "none" => {}
                "settings" => {
                    tables.push_str("[rust.package.core]\njobs = 3\neffects_budget = 5\n")
                }
                "unknown_key" => tables.push_str("[rust.package.core]\njbos = 3\n"),
                "unknown_subsection" => tables.push_str("[rust.pakcage.core]\njobs = 3\n"),
                other => panic!("package {other}"),
            }
            match sibling {
                "none" => {}
                "unknown_to_us" => tables.push_str("[go]\njbos = \"any\"\n[go.deep.er]\nx = [1]\n"),
                "all" => {
                    for id in LANGUAGE_SECTIONS.iter().filter(|id| **id != "rust") {
                        tables
                            .push_str(&format!("[{id}]\nwhatever = 1\n[{id}.package.x]\ny = 2\n"));
                    }
                }
                "not_a_table" => text.insert_str(0, "python = true\n"),
                other => panic!("sibling {other}"),
            }
            match toml {
                "valid" => {}
                "duplicate_section" => tables.push_str("[ts]\na = 1\n[ts]\nb = 1\n"),
                "duplicate_key" => tables.push_str("[ts]\na = 1\na = 2\n"),
                "syntax" => tables.push_str("[ts]\na = \n"),
                other => panic!("toml {other}"),
            }
            text.push_str(&tables);

            let shared = own != "none" || package != "none" || sibling != "none";
            let valid = toml == "valid"
                && sibling != "not_a_table"
                && matches!(
                    own,
                    "none" | "empty" | "settings" | "inline" | "budget_zero"
                )
                && matches!(package, "none" | "settings")
                && match top {
                    "none" => true,
                    "setting" | "package" => !shared,
                    _ => false,
                };
            let parsed = parse_config(&text, "tmt.toml");
            let ctx = format!("{line}\n{text}\n{parsed:?}");
            assert_eq!(parsed.is_ok(), valid, "{ctx}");
            let Ok(file) = parsed else { continue };
            assert_eq!(file.layout == Layout::Shared, shared, "{ctx}");
            let jobs = match (own, top) {
                ("settings" | "inline", _) => Some(2),
                (_, "setting") => Some(7),
                _ => None,
            };
            assert_eq!(file.defaults.jobs, jobs, "{ctx}");
            let of_core = file.package.get("core").and_then(|s| s.jobs);
            let expected = match (package, top) {
                ("settings", _) => Some(3),
                (_, "package") => Some(7),
                _ => None,
            };
            assert_eq!(of_core, expected, "{ctx}");
            let budget = (own == "budget_zero").then_some(0);
            assert_eq!(file.defaults.effects_budget, budget, "{ctx}");
            if package == "settings" {
                assert_eq!(
                    file.defaults.overlay(&file.package["core"]).effects_budget,
                    Some(5)
                );
            }
        }
        assert!(rows > 40, "the PICT table looks truncated: {rows} rows");
    }

    #[test]
    fn section_errors_name_the_place_and_the_way_out() {
        let message = |text: &str| format!("{:#}", parse_config(text, "tmt.toml").unwrap_err());
        for (text, parts) in [
            ("[rsut]\n", &["unknown section `rsut`", "rust, c, go"][..]),
            ("[Rust]\n", &["unknown section `Rust`", "case-sensitive"]),
            (
                "[mutation]\njobs = 1\n[go]\n",
                &["unknown section `mutation`"],
            ),
            ("[[mutation]]\njobs = 1\n", &["unknown section `mutation`"]),
            (
                "jobs = 2\n[go]\n",
                &["`jobs` is outside of every section", "`[rust]`"],
            ),
            (
                "[rust]\n[package.core]\n",
                &[
                    "`package` is outside of every section",
                    "`[rust.package.<name>]`",
                ],
            ),
            ("rust = 1\n", &["`rust` must be a table"]),
            ("[rust]\njbos = 1\n", &["[rust]", "unknown field `jbos`"]),
            ("[rust]\nfail_on_gaps = \"no\"\n", &["[rust]", "boolean"]),
            (
                "[rust]\nrule = [\"no-such\"]\n",
                &["unknown rule `no-such`"],
            ),
            (
                "[rust.package.core]\nexclude_rule = [\"no-such\"]\n",
                &["[rust.package.core]", "unknown rule `no-such`"],
            ),
            (
                "[rust.package.core]\nformat = \"json\"\n",
                &["[rust.package.core]", "`format`", "in `[rust]`"],
            ),
            ("[rust]\n[rust]\n", &["parsing TOML", "duplicate key"]),
            (
                "[rust]\njobs = 1\njobs = 2\n",
                &["parsing TOML", "duplicate key"],
            ),
        ] {
            let message = message(text);
            for part in parts {
                assert!(
                    message.contains(part),
                    "{text:?}: {part:?} not in {message}"
                );
            }
        }
        // What a key says is not printed raw.
        assert!(!message("[\"a\\u001b[31m\"]\n").contains('\u{1b}'));
    }

    #[test]
    fn package_sections_of_the_shared_layout_are_named_as_written() {
        let loaded = LoadedConfig {
            path: PathBuf::from("/repo/tmt.toml"),
            base_dir: PathBuf::from("/repo"),
            file: parse_config("[rust.package.my_crate]\njobs = 2\n[go]\n", "tmt.toml").unwrap(),
        };
        let workspace = WorkspacePackages {
            root: PathBuf::from("/repo/rust"),
            names: vec!["my-crate".into()],
        };
        let message = format!(
            "{:#}",
            loaded.check_package_sections(&workspace).unwrap_err()
        );
        assert!(
            message.contains("`[rust.package.my_crate]` matches no package")
                && message.contains("did you mean `[rust.package.my-crate]`?"),
            "{message}"
        );
    }

    #[test]
    fn the_file_of_the_repository_is_found_from_a_workspace_below_it() {
        let repo = temp_dir("repo-of-many-languages");
        let ws = repo.join("rust");
        let member = ws.join("crates/core");
        fs::create_dir_all(member.join("src")).unwrap();
        write(
            &ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        );
        write(&repo.join(".config/tmt.toml"), "[rust]\njobs = 2\n[go]\n");
        // Without a repository around them, the workspace is where the search ends.
        assert_eq!(discover(&member).unwrap(), None);
        fs::create_dir(repo.join(".git")).unwrap();
        let found = discover(&member).unwrap().expect("a file");
        assert_eq!(found.file.defaults.jobs, Some(2));
        assert_eq!(found.base_dir, fs::canonicalize(&repo).unwrap());
        // The nearest one is used alone, not merged with the one above.
        write(&member.join("tmt.toml"), "quiet = true\n");
        let found = discover(&member).unwrap().expect("a file");
        assert_eq!(
            (found.file.defaults.jobs, found.file.defaults.quiet),
            (None, Some(true))
        );
        // Two in one directory are an error that names both.
        write(&repo.join("tmt.toml"), "[rust]\n");
        let message = format!("{:#}", discover(&ws).unwrap_err());
        assert!(
            message.contains("multiple tmt config files") && message.contains(".config"),
            "{message}"
        );
        // A worktree has a file named `.git`: the search ends there as well.
        let tree = repo.join("tree");
        write(&tree.join(".git"), "gitdir: elsewhere\n");
        assert_eq!(discover(&tree).unwrap(), None);
        let _ = fs::remove_dir_all(&repo);
    }

    /// A manifest above the repository is none of its own, and one that is a pipe is not
    /// waited for wherever it is.
    #[cfg(unix)]
    #[test]
    fn discovery_does_not_wait_for_a_manifest_that_is_a_pipe() {
        let above = temp_dir("manifest-pipe");
        let repo = above.join("repo");
        let member = repo.join("member");
        write(
            &member.join("Cargo.toml"),
            "[package]\nname = \"p\"\nversion = \"0.1.0\"\n",
        );
        write(&repo.join("tmt.toml"), "jobs = 2\n");
        let pipe = |path: &Path| {
            let made = std::process::Command::new("mkfifo").arg(path).status();
            assert!(made.unwrap().success());
        };
        let jobs = |dir: &Path| {
            let (done, wait) = std::sync::mpsc::channel();
            let dir = dir.to_path_buf();
            std::thread::spawn(move || {
                let found = discover(&dir).map(|found| found.map(|it| it.file.defaults.jobs));
                let _ = done.send((found.unwrap(), detect_package_name(&dir)));
            });
            wait.recv_timeout(std::time::Duration::from_secs(20))
                .expect("the search waits for a pipe")
        };
        let name = Some("p".to_owned());
        pipe(&above.join("Cargo.toml"));
        // No repository and no workspace: only the directory itself is searched.
        assert_eq!(jobs(&member), (None, name.clone()));
        fs::create_dir(repo.join(".git")).unwrap();
        assert_eq!(jobs(&member), (Some(Some(2)), name.clone()));
        // Inside the repository as well, and in the directory itself.
        pipe(&repo.join("Cargo.toml"));
        assert_eq!(jobs(&member), (Some(Some(2)), name));
        assert_eq!(jobs(&repo), (Some(Some(2)), None));
        let _ = fs::remove_dir_all(&above);
    }

    /// A workspace around the repository does not make a file inside it one from above.
    #[test]
    fn a_workspace_above_the_repository_is_not_the_project() {
        let ws = temp_dir("workspace-above");
        write(&ws.join("Cargo.toml"), "[workspace]\nmembers = []\n");
        write(&ws.join("tmt.toml"), "jobs = 9\n");
        let repo = ws.join("repo");
        write(&repo.join(".git"), "gitdir: elsewhere\n");
        write(&repo.join("Cargo.toml"), "[package]\nname = \"p\"\n");
        assert_eq!(discover(&repo).unwrap(), None);
        write(&repo.join("tmt.toml"), "jobs = 2\n");
        let found = discover(&repo).unwrap().expect("a file");
        assert_eq!(found.file.defaults.jobs, Some(2));
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn rules_and_the_gap_gate_are_layered_like_the_other_settings() {
        let file = parse_config(
            "[rust]\nrule = [\"match-arm\", \"loop-control/v1\"]\nfail_on_gaps = false\n[rust.package.core]\nrule = [\"set-member\"]\nfail_on_gaps = true\n",
            "tmt.toml",
        )
        .unwrap();
        let loaded = LoadedConfig {
            path: PathBuf::from("tmt.toml"),
            base_dir: PathBuf::from("."),
            file,
        };
        let all = loaded.resolve(None, &Settings::default()).unwrap();
        assert_eq!(all.fail_on_gaps, Some(false));
        assert_eq!(
            all.rule_filter().unwrap().included(),
            ["loop-control", "match-arm"]
        );
        let core = loaded.resolve(Some("core"), &Settings::default()).unwrap();
        assert_eq!(core.fail_on_gaps, Some(true));
        assert_eq!(core.rule_filter().unwrap().included(), ["set-member"]);
        let cli = Settings {
            exclude_rule: Some(vec!["set-member".into()]),
            ..Settings::default()
        };
        // Together they leave nothing to look at.
        let message = format!("{:#}", loaded.resolve(Some("core"), &cli).unwrap_err());
        assert!(message.contains("leave no rule"), "{message}");
    }
}
