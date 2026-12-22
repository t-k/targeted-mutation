//! Findings the user has already looked at: `// tmt:ignore` comments and baseline files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result};

use crate::report::Finding;

/// What identifies a finding across runs: its kind, file, code and surviving mutants.
/// Line numbers are left out, so code that merely moves keeps its fingerprint.
pub fn fingerprint(finding: &Finding) -> String {
    fingerprint_of(finding, finding.survivors())
}

fn fingerprint_of(finding: &Finding, survivors: &[String]) -> String {
    // A mutant built on its own was an assertion gap when fingerprints were written.
    let kind = match finding {
        Finding::InputGap { .. } => "input_gap",
        Finding::AssertionGap { .. } | Finding::Survivor { .. } => "assertion_gap",
    };
    let at = finding.at();
    format!(
        "{kind}\t{}\t{}\t{}",
        at.file,
        at.code,
        survivors.join(" | ")
    )
}

/// Metadata recorded alongside a v3 baseline entry used to guard against false suppression
/// when an ID collides with a different finding.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BaselineGuard {
    pub kind: String,
    pub file: String,
    pub item: String,
    pub code: String,
    pub survivors: Vec<String>,
    /// See [`BaselineEntry::variants`].
    pub variants: Variants,
}

impl BaselineGuard {
    fn from_entry(entry: &BaselineEntry) -> Self {
        Self {
            kind: entry.kind.clone(),
            file: entry.file.clone(),
            item: entry.item.clone(),
            code: entry.code.clone(),
            survivors: entry.survivors.clone(),
            variants: entry.variants.clone(),
        }
    }

    /// Returns `Ok(())` when every non-empty metadata field matches `finding`,
    /// or `Err(description)` naming the mismatched fields.
    fn verify(&self, finding: &Finding) -> std::result::Result<(), String> {
        let at = finding.at();
        let mut diffs = Vec::new();
        if !self.kind.is_empty() && self.kind != finding.kind() {
            diffs.push(format!(
                "kind: expected {}, got {}",
                crate::report::code_span(&self.kind),
                crate::report::code_span(finding.kind())
            ));
        }
        if !self.file.is_empty() && self.file != at.file {
            diffs.push(format!(
                "file: expected {}, got {}",
                crate::report::code_span(&self.file),
                crate::report::code_span(&at.file)
            ));
        }
        if !self.item.is_empty() && self.item != at.item {
            diffs.push(format!(
                "item: expected {}, got {}",
                crate::report::code_span(&self.item),
                crate::report::code_span(&at.item)
            ));
        }
        if !self.code.is_empty() && self.code != at.code {
            diffs.push(format!(
                "code: expected {}, got {}",
                crate::report::code_span(&self.code),
                crate::report::code_span(&at.code)
            ));
        }
        if !is_for(&self.variants, finding) {
            diffs.push("another mutant, in code that is cut to the same text".to_string());
        }
        if !self.survivors.is_empty() {
            let unexpected: Vec<&str> = finding
                .survivors()
                .iter()
                .filter(|s| {
                    !self
                        .survivors
                        .iter()
                        .any(|known| finding.is_shown_as(s, known))
                })
                .map(String::as_str)
                .collect();
            if !unexpected.is_empty() {
                diffs.push(format!(
                    "new surviving mutant(s): {}",
                    unexpected.join(", ")
                ));
            }
        }
        if diffs.is_empty() {
            Ok(())
        } else {
            Err(diffs.join("; "))
        }
    }
}

/// Outcome of matching a finding against a loaded [`Baseline`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BaselineMatch {
    /// No baseline entry matched the finding's ID (or legacy fingerprint).
    NotFound,
    /// A baseline entry matched both ID and recorded metadata (or had no metadata to check).
    Suppressed,
    /// A baseline entry matched the ID, but its v3 metadata disagreed with the finding.
    Mismatched { reason: String },
}

/// The findings a baseline file lists.
#[derive(Debug, PartialEq)]
pub enum Baseline {
    /// As written before findings had names of their own: by [`fingerprint`].
    Fingerprints(BTreeSet<String>),
    /// By the name of the finding (`report::finding_id`), with optional v3 metadata guards.
    Ids {
        /// Set when the baseline file was written for a single package.
        file_package: Option<String>,
        /// Entries that record their owning package (`package -> finding id -> guards`).
        scoped: BTreeMap<String, BTreeMap<String, Vec<BaselineGuard>>>,
        /// Legacy entries (v2 or v3 without `package`) that match any package.
        unscoped: BTreeMap<String, Vec<BaselineGuard>>,
    },
}

fn check_guards(guards: &[BaselineGuard], finding: &Finding) -> BaselineMatch {
    let mut first_mismatch: Option<String> = None;
    for guard in guards {
        match guard.verify(finding) {
            Ok(()) => return BaselineMatch::Suppressed,
            Err(reason) => {
                if first_mismatch.is_none() {
                    first_mismatch = Some(reason);
                }
            }
        }
    }
    match first_mismatch {
        Some(reason) => BaselineMatch::Mismatched { reason },
        None => BaselineMatch::Suppressed,
    }
}

/// What the entries under the finding's id say, `None` where there are none.
///
/// Earlier versions gave every finding at one place the same id, now that of the first of
/// them, and wrote one entry for them all. It still accepts the survivors it lists, also
/// where they are now a finding with an id of its own. An entry for the first alone does
/// not list them: these entries know the place, and this finding is new there.
fn check_ids(
    ids: &BTreeMap<String, Vec<BaselineGuard>>,
    finding: &Finding,
) -> Option<BaselineMatch> {
    let at = finding.at();
    let under = |id: &str| ids.get(id).map(|guards| check_guards(guards, finding));
    let own = under(&at.id);
    if own == Some(BaselineMatch::Suppressed) {
        return own;
    }
    match other_id(at).and_then(|id| under(&id)) {
        Some(BaselineMatch::Suppressed) => Some(BaselineMatch::Suppressed),
        Some(_) => own.or(Some(BaselineMatch::NotFound)),
        None => own,
    }
}

impl Baseline {
    /// Verifies that a single-package baseline file is not being applied to a different package.
    pub fn validate_for_package(&self, package: &str, path: &Path) -> Result<()> {
        if let Baseline::Ids {
            file_package: Some(expected),
            ..
        } = self
            && !package.is_empty()
            && expected != package
        {
            anyhow::bail!(
                "baseline {} is for package `{expected}`, not `{package}`",
                path.display()
            );
        }
        Ok(())
    }

    /// Checks whether this baseline suppresses `finding` when analysing `package`,
    /// distinguishing a clean miss from a metadata mismatch on a matching ID.
    pub fn check_in_package(&self, package: &str, finding: &Finding) -> BaselineMatch {
        let at = finding.at();
        match self {
            Baseline::Fingerprints(prints) => {
                let earlier = fingerprint_of(finding, &finding.earlier_survivors());
                if prints.contains(&fingerprint(finding)) || prints.contains(&earlier) {
                    BaselineMatch::Suppressed
                } else {
                    BaselineMatch::NotFound
                }
            }
            Baseline::Ids {
                scoped, unscoped, ..
            } => {
                if at.id.is_empty() {
                    return BaselineMatch::NotFound;
                }
                // The package's own entries decide where it has any: an entry without a
                // package, kept for the other packages of a shared file, must not accept a
                // survivor the package's entry (written by its own run) does not.
                (!package.is_empty())
                    .then(|| scoped.get(package))
                    .flatten()
                    .and_then(|own| check_ids(own, finding))
                    .or_else(|| check_ids(unscoped, finding))
                    .unwrap_or(BaselineMatch::NotFound)
            }
        }
    }

    /// Whether this baseline suppresses `finding` when analysing `package`.
    pub fn knows_in_package(&self, package: &str, finding: &Finding) -> bool {
        matches!(
            self.check_in_package(package, finding),
            BaselineMatch::Suppressed
        )
    }
}

/// The version of the file [`write`] writes.
const VERSION: u64 = 3;
/// Earlier v2 format (list of finding ID strings).
const LEGACY_V2: u64 = 2;
/// Upper bound on reading an existing baseline file before rewriting it (16 MiB).
const MAX_BASELINE_BYTES: u64 = 16 * 1024 * 1024;

/// One structured entry in a v3 baseline file.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub package: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workspace_file: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub item: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub code: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub survivors: Vec<String>,
    #[serde(default)]
    pub reason: String,
    /// Set where the code is cut, so that another finding can have the same code and the
    /// same survivors: what is accepted of which. Entries with the same package and id have
    /// the same. In the file they are in [`FINDING_VARIANTS`].
    #[serde(skip)]
    pub variants: Variants,
}

/// The accepted survivors of each finding, by its [`Location::variant`].
///
/// [`Location::variant`]: crate::report::Location::variant
pub type Variants = BTreeMap<String, BTreeSet<String>>;

/// Whether an entry with these [`BaselineEntry::variants`] can be for the finding, and
/// accept its survivors if it lists them.
fn is_for(variants: &Variants, finding: &Finding) -> bool {
    variants.is_empty()
        || of_variant(variants, finding.at()).is_some_and(|accepted| {
            (finding.survivors().iter()).all(|shown| {
                accepted
                    .iter()
                    .any(|known| finding.is_shown_as(shown, known))
            })
        })
}

fn of_variant<'a>(
    variants: &'a Variants,
    at: &crate::report::Location,
) -> Option<&'a BTreeSet<String>> {
    variants.get(&at.variant()?)
}

/// The other id that the finding can have been accepted under. For one with an id of its
/// own it is that which the findings of the place shared; for the first of them the one it
/// had while there was another before it.
fn other_id(at: &crate::report::Location) -> Option<String> {
    let shared = crate::report::shared_finding_id(&at.id);
    if shared != at.id {
        return Some(shared.to_string());
    }
    at.variant().map(|variant| format!("{shared}~{variant}"))
}

/// The field of a baseline file with the [`BaselineEntry::variants`], by package and id. It
/// is beside the entries because versions that do not know it
/// refuse an entry with an unknown field; without it they read the file as before.
const FINDING_VARIANTS: &str = "finding_variants";

/// Scope filter describing which existing entries were evaluated by a partial run.
pub struct PartialScope<'a> {
    /// Workspace-relative line scope (`--lines` / `--since`), if any.
    pub scope: Option<&'a crate::scope::Scope>,
    /// Package-relative `--exclude-file` glob patterns.
    pub exclude_files: &'a [String],
    /// Package directory used to treat existing literal `--exclude-file` paths literally.
    pub exclude_base_dir: Option<&'a Path>,
    /// Workspace root bounding `..` literal `--exclude-file` paths (e.g. `../shared/rule?.rs`).
    pub exclude_allowed_root: Option<&'a Path>,
    /// True for sharded runs or empty scopes where no existing entries should be pruned.
    pub preserve_all_existing: bool,
}

/// Summary of a baseline write/merge operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriteSummary {
    pub written: usize,
    pub preserved: usize,
    pub removed: usize,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum RawBaselineEntry {
    Id(String),
    Detailed(Box<BaselineEntry>),
}

struct ParsedBaseline {
    baseline: Baseline,
    is_legacy_fingerprints: bool,
    entries: Vec<BaselineEntry>,
    reasons: BTreeMap<(String, String), String>,
    #[cfg_attr(not(test), allow(dead_code))]
    legacy_reasons: BTreeMap<String, String>,
}

fn read_regular_baseline(path: &Path) -> Result<String> {
    use std::io::Read as _;

    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("inspecting {}", path.display()))?;
    if !metadata.is_file() {
        anyhow::bail!("{} is not a regular file", path.display());
    }
    let file = std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut text = String::new();
    file.take(MAX_BASELINE_BYTES + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("reading {}", path.display()))?;
    let text_len = text.len() as u64;
    if text_len > MAX_BASELINE_BYTES {
        anyhow::bail!(
            "{} exceeds maximum baseline size of {MAX_BASELINE_BYTES} bytes",
            path.display()
        );
    }
    Ok(text)
}

/// Reads a baseline: the object [`write`] writes, or the list of fingerprints earlier
/// versions wrote.
pub fn load(path: &Path) -> Result<Baseline> {
    let text = read_regular_baseline(path)?;
    parse(&text).with_context(|| format!("{} is not a tmt baseline", path.display()))
}

fn parse(text: &str) -> Result<Baseline> {
    parse_full(text).map(|parsed| parsed.baseline)
}

fn parse_full(text: &str) -> Result<ParsedBaseline> {
    let mut value: serde_json::Value = serde_json::from_str(text)?;
    if value.is_array() {
        return Ok(ParsedBaseline {
            baseline: Baseline::Fingerprints(serde_json::from_value(value)?),
            is_legacy_fingerprints: true,
            entries: vec![],
            reasons: BTreeMap::new(),
            legacy_reasons: BTreeMap::new(),
        });
    }
    let file_package = match value.get("package") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(pkg)) if !pkg.is_empty() => Some(pkg.clone()),
        Some(serde_json::Value::String(_)) => None,
        Some(_) => anyhow::bail!("baseline `package` field must be a string"),
    };
    match value["version"].as_u64() {
        Some(LEGACY_V2) => {
            let ids: BTreeSet<String> = serde_json::from_value(value["findings"].take())?;
            let entries = ids
                .iter()
                .map(|id| BaselineEntry {
                    id: id.clone(),
                    package: file_package.clone().unwrap_or_default(),
                    workspace_file: String::new(),
                    kind: String::new(),
                    file: String::new(),
                    line: None,
                    item: String::new(),
                    code: String::new(),
                    survivors: vec![],
                    reason: String::new(),
                    variants: Variants::new(),
                })
                .collect();
            let mut scoped: BTreeMap<String, BTreeMap<String, Vec<BaselineGuard>>> =
                BTreeMap::new();
            let mut unscoped: BTreeMap<String, Vec<BaselineGuard>> = BTreeMap::new();
            if let Some(pkg) = &file_package {
                let pkg_map = scoped.entry(pkg.clone()).or_default();
                for id in ids {
                    pkg_map
                        .entry(id)
                        .or_default()
                        .push(BaselineGuard::default());
                }
            } else {
                for id in ids {
                    unscoped
                        .entry(id)
                        .or_default()
                        .push(BaselineGuard::default());
                }
            }
            Ok(ParsedBaseline {
                baseline: Baseline::Ids {
                    file_package,
                    scoped,
                    unscoped,
                },
                is_legacy_fingerprints: false,
                entries,
                reasons: BTreeMap::new(),
                legacy_reasons: BTreeMap::new(),
            })
        }
        Some(VERSION) => {
            let variants: BTreeMap<String, BTreeMap<String, Variants>> =
                match value.get_mut(FINDING_VARIANTS) {
                    Some(variants) => serde_json::from_value(variants.take())?,
                    None => BTreeMap::new(),
                };
            let raw_entries: Vec<RawBaselineEntry> =
                serde_json::from_value(value["findings"].take())?;
            let mut scoped: BTreeMap<String, BTreeMap<String, Vec<BaselineGuard>>> =
                BTreeMap::new();
            let mut unscoped: BTreeMap<String, Vec<BaselineGuard>> = BTreeMap::new();
            let mut entries = Vec::with_capacity(raw_entries.len());
            let mut reasons = BTreeMap::new();
            let mut legacy_reasons = BTreeMap::new();
            for raw in raw_entries {
                match raw {
                    RawBaselineEntry::Id(id) => {
                        if let Some(pkg) = &file_package {
                            scoped
                                .entry(pkg.clone())
                                .or_default()
                                .entry(id.clone())
                                .or_default()
                                .push(BaselineGuard::default());
                        } else {
                            unscoped
                                .entry(id.clone())
                                .or_default()
                                .push(BaselineGuard::default());
                        }
                        entries.push(BaselineEntry {
                            id,
                            package: file_package.clone().unwrap_or_default(),
                            workspace_file: String::new(),
                            kind: String::new(),
                            file: String::new(),
                            line: None,
                            item: String::new(),
                            code: String::new(),
                            survivors: vec![],
                            reason: String::new(),
                            variants: Variants::new(),
                        });
                    }
                    RawBaselineEntry::Detailed(entry) => {
                        let mut entry = *entry;
                        if entry.package.is_empty()
                            && let Some(pkg) = &file_package
                        {
                            entry.package = pkg.clone();
                        }
                        entry.variants = variants
                            .get(&entry.package)
                            .and_then(|ids| ids.get(&entry.id))
                            .cloned()
                            .unwrap_or_default();
                        if !entry.reason.is_empty() {
                            if !entry.package.is_empty() {
                                reasons.insert(
                                    (entry.package.clone(), entry.id.clone()),
                                    entry.reason.clone(),
                                );
                            } else {
                                legacy_reasons
                                    .entry(entry.id.clone())
                                    .or_insert_with(|| entry.reason.clone());
                            }
                        }
                        let guard = BaselineGuard::from_entry(&entry);
                        if entry.package.is_empty() {
                            unscoped.entry(entry.id.clone()).or_default().push(guard);
                        } else {
                            scoped
                                .entry(entry.package.clone())
                                .or_default()
                                .entry(entry.id.clone())
                                .or_default()
                                .push(guard);
                        }
                        entries.push(entry);
                    }
                }
            }
            Ok(ParsedBaseline {
                baseline: Baseline::Ids {
                    file_package,
                    scoped,
                    unscoped,
                },
                is_legacy_fingerprints: false,
                entries,
                reasons,
                legacy_reasons,
            })
        }
        Some(other) => anyhow::bail!("version {other} of the format is not known to this tmt"),
        None => anyhow::bail!("neither a list nor an object with a version"),
    }
}

fn read_existing(path: &Path) -> Result<Option<ParsedBaseline>> {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("inspecting {}", path.display())),
        Ok(meta) if !meta.is_file() => {
            anyhow::bail!(
                "refusing to overwrite non-regular baseline path {}",
                path.display()
            );
        }
        Ok(_) => {}
    }
    let text = read_regular_baseline(path)?;
    let parsed = parse_full(&text).with_context(|| {
        format!(
            "cannot preserve reasons from existing baseline {} (fix or remove it before rewriting)",
            path.display()
        )
    })?;
    Ok(Some(parsed))
}

/// Normalizes `base.join(rel)` lexically, without letting `..` ascend past the root
/// that `base` is relative to: `None` if `rel` is absolute or leaves that root.
pub(crate) fn normalize_within_root(base: &Path, rel: &Path) -> Option<std::path::PathBuf> {
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for component in base.components().chain(rel.components()) {
        match component {
            std::path::Component::Normal(name) => parts.push(name),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return None,
        }
    }
    Some(parts.into_iter().collect())
}

/// The workspace-relative path (with `/` separators) of the package-relative `file`, as
/// [`crate::scope::Scope`] names files: `None` for a file outside the workspace.
fn workspace_file(package_prefix: &str, file: &str) -> Option<String> {
    let path = normalize_within_root(Path::new(package_prefix), Path::new(file))?;
    let parts: Vec<_> = path
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    Some(parts.join("/"))
}

/// OS-enforced exclusive lock around baseline read-merge-write cycles, released by the
/// OS even if the holder is killed.
///
/// On Unix the lock is taken on the directory that holds the baseline: every writer of
/// the same baseline agrees on that directory whatever its `--work-dir`, target
/// directory or `TMPDIR`, and nothing is created in the user's source tree. (A lock file
/// beside the baseline could never be removed again: unlinking a lock file lets a writer
/// that already opened it and one that creates it anew both believe they hold the
/// lock.) Baselines in one directory wait for one another, for the moment a write takes.
///
/// Which lock that is must be the same for every writer of the baseline, or two of them
/// write at once. So a writer that cannot open the directory fails instead of taking
/// another lock; only a filesystem that refuses to lock directories, which it does for
/// every writer alike, makes the lock the file `.<name>.tmt-lock` beside the baseline
/// (left there). Where that file exists already, left by such a writer or by a writer
/// of 0.25.2 (which always locks it), it is locked as well, without ever being created.
/// A writer of 0.25.2 that creates it after this one looked is not excluded.
/// The error of a filesystem that does not lock directories (for every writer alike):
/// `EOPNOTSUPP`, `ENOTSUP`, `ENOLCK` or `EINVAL`.
#[cfg(unix)]
fn cannot_lock_directories(err: &std::io::Error) -> bool {
    #[cfg(target_os = "linux")]
    const CODES: [i32; 3] = [95, 37, 22];
    #[cfg(not(target_os = "linux"))]
    const CODES: [i32; 4] = [102, 45, 77, 22];
    err.kind() == std::io::ErrorKind::Unsupported
        || err.raw_os_error().is_some_and(|code| CODES.contains(&code))
}

struct BaselineWriteLock {
    _directory: Option<std::fs::File>,
    _beside: Option<std::fs::File>,
}

impl BaselineWriteLock {
    fn parent(path: &Path) -> &Path {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    }

    fn beside(path: &Path) -> std::path::PathBuf {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("baseline");
        Self::parent(path).join(format!(".{file_name}.tmt-lock"))
    }

    /// The lock on the directory: `Ok(None)` if the filesystem does not lock directories.
    #[cfg(unix)]
    fn on_directory(path: &Path) -> std::io::Result<Option<std::fs::File>> {
        let directory = std::fs::File::open(Self::parent(path))?;
        match crate::work_lock::lock_open_file(&directory) {
            Ok(()) => Ok(Some(directory)),
            Err(err) if crate::work_lock::contended(&err) => Err(err),
            // tmt:ignore a filesystem that refuses to lock a directory (NFS wants a file open for writing) is not one a test has
            Err(err) if cannot_lock_directories(&err) => Ok(None),
            // Refused (EACCES, EPERM under a security module): the next writer may be
            // let, and they would not exclude each other.
            Err(err) => Err(err),
        }
    }

    #[cfg(not(unix))]
    fn on_directory(_: &Path) -> std::io::Result<Option<std::fs::File>> {
        Ok(None)
    }

    /// The lock on the file beside the baseline if it is there: never created.
    fn on_existing_file_beside(path: &Path) -> std::io::Result<Option<std::fs::File>> {
        let beside = Self::beside(path);
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&beside)
            .or_else(|err| match err.kind() {
                std::io::ErrorKind::PermissionDenied => std::fs::File::open(&beside),
                _ => Err(err),
            });
        let file = match opened {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        crate::work_lock::lock_open_file(&file)?;
        Ok(Some(file))
    }

    /// `Ok(None)`: another writer has the lock.
    fn try_acquire(path: &Path) -> std::io::Result<Option<Self>> {
        let taken = Self::on_directory(path).and_then(|directory| match directory {
            Some(directory) => Ok(Self {
                _directory: Some(directory),
                _beside: Self::on_existing_file_beside(path)?,
            }),
            None => Ok(Self {
                _directory: None,
                _beside: Some(crate::work_lock::acquire(&Self::beside(path))?),
            }),
        });
        match taken {
            Ok(lock) => Ok(Some(lock)),
            Err(err) if crate::work_lock::contended(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Waits for the lock, unless `interrupted` says the run is to stop: then, whether the
    /// lock was had or not, nothing is to be written ([`crate::interrupt::Interrupted`]).
    fn acquire_unless(path: &Path, interrupted: &dyn Fn() -> bool) -> Result<Self> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if interrupted() {
                return Err(crate::interrupt::Interrupted.into());
            }
            match Self::try_acquire(path) {
                Ok(Some(lock)) => {
                    // A signal that came while this waited.
                    if interrupted() {
                        return Err(crate::interrupt::Interrupted.into());
                    }
                    return Ok(lock);
                }
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        anyhow::bail!(
                            "timed out waiting for another writer of a baseline in {} (lock on that directory)",
                            Self::parent(path).display()
                        );
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("locking {} for writing", path.display()));
                }
            }
        }
    }
}

fn entry_in_evaluated_scope(
    entry: &BaselineEntry,
    package: &str,
    workspace_package_prefix: &str,
    partial: Option<&PartialScope<'_>>,
    unscoped_is_ours: bool,
) -> bool {
    // Entries belonging to another package are always outside this package's scope, and
    // so are entries without a package that other packages may own.
    if !package.is_empty() && !entry.package.is_empty() && entry.package != package {
        return false;
    }
    if entry.package.is_empty() && !unscoped_is_ours {
        return false;
    }
    let Some(partial) = partial else {
        // Full analysis of this package replaces all entries of this package.
        return true;
    };
    if partial.preserve_all_existing {
        return false;
    }
    // On partial updates, never prune entries whose owning package or file is unknown.
    if (!package.is_empty() && entry.package.is_empty()) || entry.file.is_empty() {
        return false;
    }
    if crate::scope::matches_any_exclude(
        partial.exclude_files,
        &entry.file,
        partial.exclude_base_dir,
        partial.exclude_allowed_root,
    ) {
        return false;
    }
    if let Some(scope) = partial.scope {
        // A file outside the workspace is in no line scope. The package-relative file
        // decides: a stored workspace path that disagrees with it (as an older version
        // wrote for a path leaving the root) is not trusted to prune.
        let Some(ws_file) = workspace_file(workspace_package_prefix, &entry.file) else {
            return false;
        };
        if !entry.workspace_file.is_empty() && entry.workspace_file != ws_file {
            return false;
        }
        // Only prune existing entries when the entire file was in scope; a narrow line
        // range may miss an entry whose line number shifted after earlier edits.
        if !scope.covers_whole_file(&ws_file) {
            return false;
        }
    }
    true
}

/// Which packages the entries of a baseline file being written can belong to.
#[derive(Clone, Copy, Debug, Default)]
pub struct WriteTarget<'a> {
    /// Set for a single-package run (not a workspace batch): the file's top-level
    /// `package` is set to it when every entry ends up belonging to it.
    pub single_package: Option<&'a str>,
    /// The package is the only member of its workspace.
    pub sole_member: bool,
}

/// [`write_scoped`] for a target whose workspace is known: where the package is the only
/// member of its workspace and the file records no other package, entries without a
/// package are this package's, so a full analysis replaces them (moving their reasons to
/// the findings they match) and drops those it no longer finds.
pub fn write_scoped_for(
    path: &Path,
    package: &str,
    workspace_package_prefix: &str,
    findings: &[Finding],
    partial: Option<&PartialScope<'_>>,
    target: WriteTarget<'_>,
) -> Result<WriteSummary> {
    write_scoped_unless(
        path,
        package,
        workspace_package_prefix,
        findings,
        partial,
        target,
        &crate::interrupt::is_interrupted,
    )
}

/// Writes or merges findings for one package into a v3 baseline file.
///
/// - `workspace_package_prefix` is the package directory relative to the Cargo workspace root
///   (e.g. `"crates/pricing"` or `""`), used to normalize `workspace_file` consistently with `Scope`.
/// - Entries of other packages are always preserved along with their reasons, and so are
///   entries recorded without a package (v2 IDs, v3 objects without `package`), which any
///   member of a workspace may own: this function knows nothing of the workspace and
///   treats the file as shared ([`write_scoped_for`] is told when the package is the
///   workspace's only member). A finding that matches such an entry gets an entry of its
///   own for this package, with the entry's reason.
/// - When `partial` is `Some`, existing entries outside the evaluated scope are preserved
///   as well. Legacy v1 fingerprint baselines cannot be partially merged and are rejected
///   without modifying the file.
/// - When `single_package` is `Some(pkg)` and all resulting entries belong to `pkg`,
///   the top-level `package` metadata is set so misdirected single-package baselines are
///   caught; a file that keeps entries without a package is never pinned.
///
/// A signal that comes before the new text replaces the old ([`crate::interrupt`]) leaves
/// the file as it was, with [`crate::interrupt::Interrupted`].
pub fn write_scoped(
    path: &Path,
    package: &str,
    workspace_package_prefix: &str,
    findings: &[Finding],
    partial: Option<&PartialScope<'_>>,
    single_package: Option<&str>,
) -> Result<WriteSummary> {
    let target = WriteTarget {
        single_package,
        sole_member: false,
    };
    write_scoped_for(
        path,
        package,
        workspace_package_prefix,
        findings,
        partial,
        target,
    )
}

fn write_scoped_unless(
    path: &Path,
    package: &str,
    workspace_package_prefix: &str,
    findings: &[Finding],
    partial: Option<&PartialScope<'_>>,
    target: WriteTarget<'_>,
    interrupted: &dyn Fn() -> bool,
) -> Result<WriteSummary> {
    let single_package = target.single_package;
    let _lock = BaselineWriteLock::acquire_unless(path, interrupted)?;
    let existing = read_existing(path)?;
    if let Some(parsed) = &existing
        && parsed.is_legacy_fingerprints
        && partial.is_some()
    {
        anyhow::bail!(
            "cannot partially update legacy v1 fingerprint baseline {} (run a full package analysis without scope filters to migrate it to v3)",
            path.display()
        );
    }
    let (existing_entries, reasons) = match existing {
        Some(parsed) => (parsed.entries, parsed.reasons),
        None => (vec![], BTreeMap::new()),
    };

    let has_other_packages = !package.is_empty()
        && existing_entries
            .iter()
            .any(|e| !e.package.is_empty() && e.package != package);
    // Entries without a package may belong to any member of the workspace: they are this
    // package's to replace, prune or move to it only where it is the workspace's only
    // member and the file records no other package. (A file with a top-level `package`
    // has none: its entries are read as that package's.)
    let unscoped_is_ours = package.is_empty() || (target.sole_member && !has_other_packages);
    let can_migrate_unscoped = !package.is_empty() && unscoped_is_ours;
    let unscoped_entries: Vec<BaselineEntry> = existing_entries
        .iter()
        .filter(|e| e.package.is_empty())
        .cloned()
        .collect();

    // What can have accepted a finding under its other id (see `other_id`).
    let together: Vec<BaselineEntry> = existing_entries
        .iter()
        .filter(|e| e.package == package || e.package.is_empty())
        .cloned()
        .collect();

    // The IDs the package has entries of its own for: there those decide, and an entry
    // without a package under the same ID accepts nothing for the package.
    let own_ids: BTreeSet<String> = existing_entries
        .iter()
        .filter(|e| !package.is_empty() && e.package == package)
        .map(|e| e.id.clone())
        .collect();

    // Entries kept as they were, every one of them: entries that share a package and an
    // ID are distinct guards (accepting different survivors) with their own reasons.
    let mut kept: BTreeMap<(String, String), Vec<BaselineEntry>> = BTreeMap::new();
    let mut in_scope_keys: BTreeSet<(String, String)> = BTreeSet::new();
    for entry in existing_entries {
        let key = (entry.package.clone(), entry.id.clone());
        if entry_in_evaluated_scope(
            &entry,
            package,
            workspace_package_prefix,
            partial,
            unscoped_is_ours,
        ) {
            in_scope_keys.insert(key);
        } else if !kept.get(&key).is_some_and(|same| same.contains(&entry)) {
            kept.entry(key).or_default().push(entry);
        }
    }

    // Whether `entry` recorded `finding` at the same place, so that the survivors it
    // accepted are the finding's too.
    let same_site = |entry: &BaselineEntry, finding: &Finding| {
        let at = finding.at();
        entry.kind == finding.kind()
            && entry.file == at.file
            && entry.item == at.item
            && entry.code == at.code
            && (entry.variants.is_empty() || of_variant(&entry.variants, at).is_some())
    };
    let mut written_entries: BTreeMap<(String, String), BaselineEntry> = BTreeMap::new();
    // Entries without a package found again and moved to this package.
    let mut moved: BTreeSet<String> = BTreeSet::new();
    // Entries found again as findings with ids of their own.
    let mut divided: BTreeSet<(String, String)> = BTreeSet::new();
    for finding in findings {
        let at = finding.at();
        let pkg = package.to_string();
        let key = (pkg.clone(), at.id.clone());
        // What this finding replaces: the package's own entries kept under its name and,
        // where entries without a package are this package's, those that accept it.
        // An entry kept under the same package and ID for another place (a distinct
        // guard) is not this finding's to replace.
        let (mut replaced, others): (Vec<_>, Vec<_>) = kept
            .remove(&key)
            .unwrap_or_default()
            .into_iter()
            .partition(|prev| {
                same_site(prev, finding) || BaselineGuard::from_entry(prev).verify(finding).is_ok()
            });
        // The file's reason for the ID may be that other place's.
        let other_places = !others.is_empty();
        if other_places {
            kept.insert(key.clone(), others);
        }
        if can_migrate_unscoped {
            let unscoped_key = (String::new(), at.id.clone());
            if let Some(entries) = kept.get_mut(&unscoped_key) {
                // In a partial run, an entry for the same place that accepts other
                // survivors (not evaluated this time) is the finding's as well: left
                // behind, the package's new entry would decide alone and those survivors
                // would no longer be accepted. Not where the package had an entry of its
                // own: the one without a package accepted nothing for it then, and must
                // not start to.
                let carries = partial.is_some() && !own_ids.contains(&at.id);
                let (matching, others): (Vec<_>, Vec<_>) =
                    std::mem::take(entries).into_iter().partition(|e| {
                        BaselineGuard::from_entry(e).verify(finding).is_ok()
                            || (carries && same_site(e, finding))
                    });
                *entries = others;
                if entries.is_empty() {
                    kept.remove(&unscoped_key);
                }
                if !matching.is_empty() {
                    moved.insert(at.id.clone());
                }
                replaced.extend(matching);
            }
            if in_scope_keys.contains(&unscoped_key) {
                moved.insert(at.id.clone());
            }
        }
        let workspace_file = workspace_file(workspace_package_prefix, &at.file).unwrap_or_default();
        // Inherit legacy unscoped reason only from an entry whose metadata matches this finding.
        let matching_unscoped_reason = unscoped_entries.iter().find_map(|entry| {
            (entry.id == at.id
                && !entry.reason.is_empty()
                && (BaselineGuard::from_entry(entry).verify(finding).is_ok()
                    || (can_migrate_unscoped
                        && partial.is_some()
                        && !own_ids.contains(&at.id)
                        && same_site(entry, finding))))
            .then(|| entry.reason.clone())
        });
        let other = other_id(at);
        let was_together: Vec<&BaselineEntry> = together
            .iter()
            .filter(|entry| {
                Some(&entry.id) == other.as_ref()
                    // The package's own entries decide where it has any.
                    && (entry.package == package || !own_ids.contains(&entry.id))
                    && BaselineGuard::from_entry(entry).verify(finding).is_ok()
            })
            .collect();
        // Those without a package may be another member's, and stay then.
        let ours = |entry: &&&BaselineEntry| entry.package == package || unscoped_is_ours;
        for entry in was_together.iter().filter(ours) {
            divided.insert((entry.package.clone(), entry.id.clone()));
        }
        // The reason of the entry for this place where one was kept; the file's reason
        // for the ID otherwise.
        let reason = replaced
            .iter()
            .find(|prev| prev.package == pkg && !prev.reason.is_empty())
            .map(|prev| prev.reason.clone())
            .or_else(|| reasons.get(&key).filter(|_| !other_places).cloned())
            .or(matching_unscoped_reason)
            .or_else(|| {
                (was_together.iter())
                    .find(|entry| !entry.reason.is_empty())
                    .map(|entry| entry.reason.clone())
            })
            .unwrap_or_default();
        // On partial updates, preserve previously accepted survivors for the same finding
        // (when its static metadata still matches) so a shard or filtered run does not drop
        // already-accepted variants that were not evaluated in this run.
        let mut survivors = finding.survivors().to_vec();
        if partial.is_some() {
            let mut merged: Vec<String> = vec![];
            // Not those of an entry without a package that the package's own entry was
            // hiding: they were not accepted for the package, and are not now.
            let hidden = |prev: &BaselineEntry| prev.package.is_empty() && own_ids.contains(&at.id);
            for prev in replaced
                .iter()
                .filter(|prev| same_site(prev, finding) && !hidden(prev))
            {
                for s in &prev.survivors {
                    // The finding shows it, in the wording of today.
                    let reworded = !survivors.contains(s) && finding.has_survivor(s);
                    if !reworded && !merged.contains(s) {
                        merged.push(s.clone());
                    }
                }
            }
            if !merged.is_empty() {
                for s in survivors {
                    if !merged.contains(&s) {
                        merged.push(s);
                    }
                }
                survivors = merged;
            }
        }
        // Code that is cut can be that of several findings at the place, and so can their
        // survivors: the entry says which it is for. A partial run keeps what the entries
        // it replaces were for, which is all of them where they do not say.
        let cut = |text: &String| crate::report::is_cut(text);
        let mut variants = Variants::new();
        if let Some(variant) = at.variant()
            && (cut(&at.code) || survivors.iter().any(cut))
            && !(partial.is_some() && replaced.iter().any(|prev| prev.variants.is_empty()))
        {
            variants.insert(variant, finding.survivors().iter().cloned().collect());
            for prev in replaced.iter().filter(|_| partial.is_some()) {
                for (variant, accepted) in &prev.variants {
                    let all = variants.entry(variant.clone()).or_default();
                    all.extend(accepted.iter().cloned());
                }
            }
        }
        // Two findings with one ID (none of a report, but the caller may have merged
        // some): one entry accepts the survivors of both, or the later would replace the
        // earlier.
        if let Some(earlier) = written_entries.get_mut(&key) {
            for survivor in survivors {
                if !earlier.survivors.contains(&survivor) {
                    earlier.survivors.push(survivor);
                }
            }
            if earlier.reason.is_empty() {
                earlier.reason = reason;
            }
            continue;
        }
        written_entries.insert(
            key,
            BaselineEntry {
                id: at.id.clone(),
                package: pkg,
                workspace_file,
                kind: finding.kind().to_string(),
                file: at.file.clone(),
                line: Some(at.line),
                item: at.item.clone(),
                code: at.code.clone(),
                survivors,
                reason,
                variants,
            },
        );
    }

    let preserved = kept.values().map(Vec::len).sum();
    // An entry without a package that was found again was moved, not removed.
    let removed = in_scope_keys
        .iter()
        .filter(|key| !written_entries.contains_key(*key) && !divided.contains(*key))
        .filter(|(pkg, id)| !(pkg.is_empty() && moved.contains(id)))
        .count();
    let mut by_key = kept;
    for (key, entry) in written_entries {
        by_key.entry(key).or_default().push(entry);
    }
    let entries: Vec<BaselineEntry> = by_key.into_values().flatten().collect();
    let written = entries.len();

    let top_level_package = single_package.and_then(|pkg| {
        if pkg.is_empty() {
            return None;
        }
        let has_other_or_unscoped = entries
            .iter()
            .any(|e| e.package.is_empty() || e.package != pkg);
        (!has_other_or_unscoped).then(|| pkg.to_string())
    });

    let mut text = render_entries(&entries, top_level_package.as_deref());
    text.push('\n');
    let text_len = text.len() as u64;
    if text_len > MAX_BASELINE_BYTES {
        anyhow::bail!(
            "baseline {} would exceed maximum size of {MAX_BASELINE_BYTES} bytes",
            path.display()
        );
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("baseline");
    let tmp = parent.join(format!(
        ".{file_name}.tmt-tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    // The new text keeps the permissions of the file it replaces, and is on disk before
    // its name is: a crash leaves the old baseline or the new one, never an empty file.
    let permissions = std::fs::symlink_metadata(path)
        .ok()
        .map(|metadata| metadata.permissions());
    let staged = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // Replacing a baseline: readable by its owner alone until it has the baseline's
        // permissions. A new one is created as any file is.
        #[cfg(unix)]
        if permissions.is_some() {
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(text.as_bytes())?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        // tmt:ignore durability across a power loss, which a test cannot observe
        file.sync_all()
    })();
    if let Err(err) = staged {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("writing {}", path.display()));
    }
    // The last moment the old text can be kept.
    if interrupted() {
        let _ = std::fs::remove_file(&tmp);
        return Err(crate::interrupt::Interrupted.into());
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("replacing {}", path.display()));
    }
    sync_directory(parent);
    Ok(WriteSummary {
        written,
        preserved,
        removed,
    })
}

/// Makes a rename in `directory` durable. Best effort: the new file is in place already,
/// and a filesystem that cannot sync a directory is no reason to fail the run.
pub(crate) fn sync_directory(directory: &Path) {
    #[cfg(unix)]
    // tmt:ignore durability across a power loss, which a test cannot observe
    if let Ok(directory) = std::fs::File::open(directory) {
        let _ = directory.sync_all();
    }
    #[cfg(not(unix))]
    let _ = directory;
}

pub fn write(path: &Path, findings: &[Finding]) -> Result<()> {
    write_scoped(path, "", "", findings, None, None).map(|_| ())
}

#[cfg(test)]
fn render(findings: &[Finding]) -> String {
    let entries: Vec<BaselineEntry> = findings
        .iter()
        .map(|finding| {
            let at = finding.at();
            BaselineEntry {
                id: at.id.clone(),
                package: String::new(),
                workspace_file: at.file.clone(),
                kind: finding.kind().to_string(),
                file: at.file.clone(),
                line: Some(at.line),
                item: at.item.clone(),
                code: at.code.clone(),
                survivors: finding.survivors().to_vec(),
                reason: String::new(),
                variants: Variants::new(),
            }
        })
        .collect();
    render_entries(&entries, None)
}

fn render_entries(entries: &[BaselineEntry], package: Option<&str>) -> String {
    #[derive(serde::Serialize)]
    struct BaselineFile<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        package: Option<&'a str>,
        findings: &'a [BaselineEntry],
        #[serde(
            rename = "finding_variants",
            skip_serializing_if = "BTreeMap::is_empty"
        )]
        variants: BTreeMap<&'a str, BTreeMap<&'a str, Variants>>,
        version: u64,
    }
    // Not where one of the entries under the id is for all the findings there.
    let for_all: BTreeSet<(&str, &str)> = (entries.iter())
        .filter(|entry| entry.variants.is_empty())
        .map(|entry| (entry.package.as_str(), entry.id.as_str()))
        .collect();
    let mut variants: BTreeMap<&str, BTreeMap<&str, Variants>> = BTreeMap::new();
    for entry in entries {
        if !for_all.contains(&(entry.package.as_str(), entry.id.as_str())) {
            let of_package = variants.entry(&entry.package).or_default();
            let of_id = of_package.entry(&entry.id).or_default();
            for (variant, accepted) in &entry.variants {
                let all = of_id.entry(variant.clone()).or_default();
                all.extend(accepted.iter().cloned());
            }
        }
    }

    serde_json::to_string_pretty(&BaselineFile {
        package,
        findings: entries,
        variants,
        version: VERSION,
    })
    .expect("baseline entries serialise")
}

/// A single selector inside `// tmt:ignore[...]`: a finding kind, a 1-based column (`@COL`),
/// an optional mutation suffix (`:MUTATION`, e.g. `:trunc`), or combinations (`kind@COL:MUTATION`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct IgnoreFilter {
    /// `None` matches any finding kind; `Some(kind)` matches only that kind.
    pub kind: Option<String>,
    /// `None` matches any column on the line; `Some(col)` matches only that 1-based column.
    pub column: Option<usize>,
    /// `None` matches any surviving mutation; `Some(m)` matches only findings whose survivors
    /// all match `m` (e.g. `trunc` matches `.trunc()`, leaving `.ceil()` unhidden).
    pub mutation: Option<String>,
}

fn survivor_matches_mutation(survivor: &str, mutation: &str) -> bool {
    let trimmed = survivor.trim().trim_matches('`');
    match mutation {
        "floor" | "ceil" | "round" | "trunc" => trimmed.ends_with(&format!(".{mutation}()")),
        other => survivor.contains(other),
    }
}

impl IgnoreFilter {
    pub fn matches(&self, kind: &str, column: usize) -> bool {
        self.mutation.is_none()
            && self.kind.as_deref().is_none_or(|k| k == kind)
            && self.column.is_none_or(|c| c == column)
    }

    pub fn matches_finding(&self, kind: &str, column: usize, survivors: &[String]) -> bool {
        if !self.kind.as_deref().is_none_or(|k| k == kind)
            || !self.column.is_none_or(|c| c == column)
        {
            return false;
        }
        match &self.mutation {
            None => true,
            Some(pat) => {
                !survivors.is_empty() && survivors.iter().all(|s| survivor_matches_mutation(s, pat))
            }
        }
    }
}

/// Which findings a `// tmt:ignore` comment suppresses on a line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IgnoreScope {
    /// Suppresses all finding kinds and columns on the line (`// tmt:ignore ...`).
    All,
    /// Suppresses only findings matching at least one filter (`// tmt:ignore[input_gap, @18, survivor@32] ...`).
    Filters(BTreeSet<IgnoreFilter>),
}

/// Parsed `// tmt:ignore` directive(s) effective on a single source line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineIgnore {
    pub scope: IgnoreScope,
    pub reason: String,
}

impl LineIgnore {
    /// Returns true if this directive matches `kind` without column restriction (for backwards
    /// compatibility with callers that only check finding kinds).
    pub fn matches_kind(&self, kind: &str) -> bool {
        match &self.scope {
            IgnoreScope::All => true,
            IgnoreScope::Filters(filters) => filters
                .iter()
                .any(|f| f.column.is_none() && f.kind.as_deref().is_none_or(|k| k == kind)),
        }
    }

    /// Returns true if this directive matches a finding with `kind` at 1-based `column`
    /// without mutation-specific filtering.
    pub fn matches(&self, kind: &str, column: usize) -> bool {
        match &self.scope {
            IgnoreScope::All => true,
            IgnoreScope::Filters(filters) => filters.iter().any(|f| f.matches(kind, column)),
        }
    }

    /// Returns true if this directive matches a finding with `kind`, 1-based `column`,
    /// and surviving mutant descriptions `survivors`.
    pub fn matches_finding(&self, kind: &str, column: usize, survivors: &[String]) -> bool {
        match &self.scope {
            IgnoreScope::All => true,
            IgnoreScope::Filters(filters) => filters
                .iter()
                .any(|f| f.matches_finding(kind, column, survivors)),
        }
    }

    fn merge(&mut self, other: LineIgnore) {
        match (&mut self.scope, other.scope) {
            (IgnoreScope::All, IgnoreScope::All) => {
                // Later (inline) unscoped comment overrides standalone line above.
                self.reason = other.reason;
            }
            (IgnoreScope::All, IgnoreScope::Filters(_)) => {}
            (slot, IgnoreScope::All) => {
                *slot = IgnoreScope::All;
                // An inline unscoped directive supersedes a scoped reason from above.
                self.reason = other.reason;
            }
            (IgnoreScope::Filters(existing), IgnoreScope::Filters(extra)) => {
                existing.extend(extra);
                if !other.reason.is_empty() {
                    self.reason = other.reason;
                }
            }
        }
    }
}

/// Diagnostic produced while parsing a `// tmt:ignore[...]` directive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IgnoreWarning {
    /// `// tmt:ignore[]` with an empty selector list.
    EmptyScope { line: usize },
    /// An unrecognised kind or invalid `@COL` selector inside `// tmt:ignore[...]`.
    InvalidToken { line: usize, token: String },
}

/// Individual `// tmt:ignore` comment entry for unused-directive diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IgnoreDirectiveEntry {
    pub comment_line: usize,
    pub target_lines: Vec<usize>,
    pub scope: IgnoreScope,
}

impl IgnoreDirectiveEntry {
    pub fn is_active(&self) -> bool {
        match &self.scope {
            IgnoreScope::All => true,
            IgnoreScope::Filters(filters) => !filters.is_empty(),
        }
    }

    pub fn matches(&self, line: usize, kind: &str, column: usize) -> bool {
        if !self.target_lines.contains(&line) {
            return false;
        }
        match &self.scope {
            IgnoreScope::All => true,
            IgnoreScope::Filters(filters) => filters.iter().any(|f| f.matches(kind, column)),
        }
    }

    pub fn matches_finding(
        &self,
        line: usize,
        kind: &str,
        column: usize,
        survivors: &[String],
    ) -> bool {
        if !self.target_lines.contains(&line) {
            return false;
        }
        match &self.scope {
            IgnoreScope::All => true,
            IgnoreScope::Filters(filters) => filters
                .iter()
                .any(|f| f.matches_finding(kind, column, survivors)),
        }
    }
}

/// Full result of scanning a source file for `// tmt:ignore` comments.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedLineIgnores {
    pub directives: BTreeMap<usize, LineIgnore>,
    pub entries: Vec<IgnoreDirectiveEntry>,
    pub warnings: Vec<IgnoreWarning>,
}

/// Known finding-kind names accepted inside `// tmt:ignore[...]`.
const IGNORE_KINDS: &[&str] = &["input_gap", "assertion_gap", "survivor"];

pub(crate) fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// Suggests the closest valid `// tmt:ignore[...]` selector for a mistyped token, if any.
pub fn suggest_ignore_scope(raw: &str) -> Option<String> {
    let token = raw.trim();
    if token.is_empty() {
        return None;
    }
    let (base, mutation_part) = match token.split_once(':') {
        Some((b, m)) => {
            let m = m.trim();
            if m.is_empty() {
                return None;
            }
            (b.trim(), Some(m))
        }
        None => (token, None),
    };
    let (kind_part, col_part) = match base.split_once('@') {
        Some((k, c)) => (k.trim(), Some(c.trim())),
        None => (base, None),
    };
    let valid_col = match col_part {
        Some(c) => {
            let parsed = c.parse::<usize>().ok()?;
            if parsed == 0 {
                return None;
            }
            Some(parsed)
        }
        None => None,
    };
    if kind_part.is_empty() {
        return None;
    }
    let normalized = kind_part.to_ascii_lowercase().replace('-', "_");
    let best = IGNORE_KINDS
        .iter()
        .copied()
        .filter_map(|candidate| {
            let dist = levenshtein(&normalized, candidate);
            let max_dist = if candidate.starts_with(&normalized) && normalized.len() >= 3 {
                candidate.len()
            } else {
                3
            };
            (dist <= max_dist).then_some((dist, candidate))
        })
        .min_by_key(|(dist, _)| *dist)
        .map(|(_, candidate)| candidate)?;
    let mut suggestion = match valid_col {
        Some(col) => format!("{best}@{col}"),
        None => best.to_string(),
    };
    if let Some(m) = mutation_part {
        suggestion.push(':');
        suggestion.push_str(m);
    }
    (suggestion != token).then_some(suggestion)
}

fn parse_ignore_filter(raw: &str) -> Option<IgnoreFilter> {
    let token = raw.trim();
    if token.is_empty() {
        return None;
    }
    let (base, mutation) = match token.split_once(':') {
        Some((b, m)) => {
            let m = m.trim();
            if m.is_empty() {
                return None;
            }
            (b.trim(), Some(m.to_string()))
        }
        None => (token, None),
    };
    let (kind_part, col_part) = match base.split_once('@') {
        Some((k, c)) => (k.trim(), Some(c.trim())),
        None => (base, None),
    };
    let column = match col_part {
        Some(c) => {
            let parsed = c.parse::<usize>().ok()?;
            if parsed == 0 {
                return None;
            }
            Some(parsed)
        }
        None => None,
    };
    let kind = if kind_part.is_empty() {
        column?;
        None
    } else {
        let normalized = kind_part.replace('-', "_");
        if matches!(
            normalized.as_str(),
            "input_gap" | "assertion_gap" | "survivor"
        ) {
            Some(normalized)
        } else {
            return None;
        }
    };
    Some(IgnoreFilter {
        kind,
        column,
        mutation,
    })
}

fn parse_ignore_comment(
    comment: &str,
    line: usize,
    warnings: &mut Vec<IgnoreWarning>,
) -> Option<LineIgnore> {
    let rest = comment.trim_start().strip_prefix("tmt:ignore")?;
    if let Some(bracketed) = rest.strip_prefix('[') {
        let close = bracketed.find(']')?;
        let inside = &bracketed[..close];
        let after = &bracketed[close + 1..];
        if !(after.is_empty() || after.starts_with(|c: char| c.is_whitespace() || c == ':')) {
            return None;
        }
        let mut filters = BTreeSet::new();
        if inside.trim().is_empty() {
            warnings.push(IgnoreWarning::EmptyScope { line });
        } else {
            for token in inside.split(',') {
                if let Some(filter) = parse_ignore_filter(token) {
                    filters.insert(filter);
                } else {
                    warnings.push(IgnoreWarning::InvalidToken {
                        line,
                        token: token.trim().to_string(),
                    });
                }
            }
        }
        let reason = after.trim_start_matches(':').trim().to_string();
        return Some(LineIgnore {
            scope: IgnoreScope::Filters(filters),
            reason,
        });
    }
    if rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace() || c == ':') {
        let reason = rest.trim_start_matches(':').trim().to_string();
        return Some(LineIgnore {
            scope: IgnoreScope::All,
            reason,
        });
    }
    None
}

/// Lines covered by an unscoped `// tmt:ignore` comment, with the reason given after it. A
/// standalone comment line covers its own line and the next one (so it can sit above the
/// code); an end-of-line comment covers only its own line. For scoped directives
/// (`// tmt:ignore[input_gap]` or `// tmt:ignore[@18]`), use [`line_ignores`] or [`parse_line_ignores`].
pub fn ignored_lines(source: &str) -> BTreeMap<usize, String> {
    line_ignores(source)
        .into_iter()
        .filter(|(_, ignore)| matches!(ignore.scope, IgnoreScope::All))
        .map(|(line, ignore)| (line, ignore.reason))
        .collect()
}

/// Lines covered by `// tmt:ignore` or `// tmt:ignore[scope, ...]` comments.
/// A standalone comment line covers its own line and the next one; an end-of-line
/// comment covers only its own line. Multiple directives targeting the same line are merged.
pub fn line_ignores(source: &str) -> BTreeMap<usize, LineIgnore> {
    parse_line_ignores(source).directives
}

/// Scans `source` for `// tmt:ignore` directives, returning merged per-line rules,
/// individual comment entries (for unused-directive detection), and syntax/scope warnings.
pub fn parse_line_ignores(source: &str) -> ParsedLineIgnores {
    let mut parsed = ParsedLineIgnores::default();
    let bytes = source.as_bytes();
    let mut i = 0;
    let mut line = 1usize;
    let mut line_start = 0usize;
    let mut block_depth = 0usize;
    while i < bytes.len() {
        if block_depth > 0 {
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_depth += 1;
                i += 2;
            } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block_depth -= 1;
                i += 2;
            } else {
                if bytes[i] == b'\n' {
                    line += 1;
                    line_start = i + 1;
                }
                i += 1;
            }
            continue;
        }
        match bytes[i] {
            b'\n' => {
                line += 1;
                line_start = i + 1;
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                let comment_start = i + 2;
                let mut end = comment_start;
                while end < bytes.len() && bytes[end] != b'\n' {
                    end += 1;
                }
                let comment = &source[comment_start..end];
                if let Some(directive) = parse_ignore_comment(comment, line, &mut parsed.warnings) {
                    let standalone = source[line_start..i].trim().is_empty();
                    let target_lines = if standalone {
                        vec![line, line + 1]
                    } else {
                        vec![line]
                    };
                    parsed.entries.push(IgnoreDirectiveEntry {
                        comment_line: line,
                        target_lines,
                        scope: directive.scope.clone(),
                    });
                    parsed
                        .directives
                        .entry(line)
                        .and_modify(|existing| existing.merge(directive.clone()))
                        .or_insert_with(|| directive.clone());
                    if standalone {
                        parsed
                            .directives
                            .entry(line + 1)
                            .and_modify(|existing| existing.merge(directive.clone()))
                            .or_insert(directive);
                    }
                }
                i = end;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                block_depth = 1;
                i += 2;
            }
            // Raw strings: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`.
            b'r' if raw_string_hashes(bytes, i).is_some() => {
                let hashes = raw_string_hashes(bytes, i).unwrap();
                i += 1 + hashes + 1;
                while i < bytes.len() {
                    if bytes[i] == b'\n' {
                        line += 1;
                        line_start = i + 1;
                    }
                    if bytes[i] == b'"'
                        && bytes
                            .get(i + 1..i + 1 + hashes)
                            .is_some_and(|s| s.iter().all(|b| *b == b'#'))
                    {
                        i += 1 + hashes;
                        break;
                    }
                    i += 1;
                }
            }
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        if bytes.get(i + 1) == Some(&b'\n') {
                            line += 1;
                            line_start = i + 2;
                        }
                        i = (i + 2).min(bytes.len());
                        continue;
                    }
                    if bytes[i] == b'\n' {
                        line += 1;
                        line_start = i + 1;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            // Character literals (`'"'`, `'\\'`, `'\''`, `'a'`); lifetimes (`'a`) have no closing `'`.
            b'\'' => {
                if bytes.get(i + 1) == Some(&b'\\') && bytes.get(i + 2).is_some_and(|&b| b != b'\n')
                {
                    // Escape char literal such as `'\''`, `'\"'`, `'\\'`, `'\x7f'`, `'\u{...}'`.
                    // Start after the escaped byte so `'\''` does not close on the escaped quote.
                    let mut j = i + 3;
                    while j < bytes.len() && bytes[j] != b'\n' && bytes[j] != b'\'' {
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b'\'') {
                        i = j + 1;
                    } else {
                        i += 1;
                    }
                } else if let Some(ch) = source[i + 1..].chars().next()
                    && bytes.get(i + 1 + ch.len_utf8()) == Some(&b'\'')
                {
                    i += 1 + ch.len_utf8() + 1;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    parsed
}

fn raw_string_hashes(bytes: &[u8], r_pos: usize) -> Option<usize> {
    // Reject identifier suffixes like `str"..."` (except `br"` / `cr"`).
    if r_pos > 0 {
        let prev = bytes[r_pos - 1];
        let is_prefix =
            (prev == b'b' || prev == b'c') && (r_pos == 1 || !is_ident_byte(bytes[r_pos - 2]));
        if is_ident_byte(prev) && !is_prefix {
            return None;
        }
    }
    let mut hashes = 0;
    while bytes.get(r_pos + 1 + hashes) == Some(&b'#') {
        hashes += 1;
    }
    (bytes.get(r_pos + 1 + hashes) == Some(&b'"')).then_some(hashes)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Location;

    fn gap(line: usize, code: &str, survivors: &[&str]) -> Finding {
        Finding::AssertionGap {
            at: Location {
                file: "src/lib.rs".into(),
                line,
                column: 5,
                code: code.into(),
                ..Location::default()
            },
            survivors: survivors.iter().map(|s| s.to_string()).collect(),
            tests: vec!["tests::t".into()],
            effects: vec![],
            effects_of: None,
            effects_missing: None,
            witness: None,
            likely_equivalent: None,
        }
    }

    #[test]
    fn a_baseline_knows_findings_by_name_and_old_ones_by_fingerprint() {
        let named = |id: &str, survivors: &[&str]| {
            let mut finding = gap(10, "a > b", survivors);
            let Finding::AssertionGap { at, .. } = &mut finding else {
                unreachable!()
            };
            at.id = id.to_string();
            finding
        };
        let one = named("assertion_gap|src/lib.rs|f|a > b|0", &["`a >= b`"]);
        let other = named("assertion_gap|src/lib.rs|g|a > b|0", &["`a >= b`"]);
        let written = render(std::slice::from_ref(&one));
        let baseline = parse(&written).unwrap();
        assert!(baseline.knows_in_package("", &one));
        // The same code in another function is another finding.
        assert!(!baseline.knows_in_package("", &other));
        // A newly surviving mutant at the same site must not be hidden by the baseline.
        assert!(!baseline.knows_in_package(
            "",
            &named(
                "assertion_gap|src/lib.rs|f|a > b|0",
                &["`a >= b`", "the negation"]
            )
        ));
        assert!(matches!(
            baseline.check_in_package(
                "",
                &named(
                    "assertion_gap|src/lib.rs|f|a > b|0",
                    &["`a >= b`", "the negation"]
                )
            ),
            BaselineMatch::Mismatched { ref reason } if reason.contains("the negation")
        ));
        // A v2 baseline (ID strings only, no recorded survivors) remains site-scoped for migration.
        let v2 =
            parse(r#"{"version": 2, "findings": ["assertion_gap|src/lib.rs|f|a > b|0"]}"#).unwrap();
        assert!(v2.knows_in_package(
            "",
            &named(
                "assertion_gap|src/lib.rs|f|a > b|0",
                &["`a >= b`", "the negation"]
            )
        ));
        // An entry recorded for one package suppresses only in that package; an entry
        // without a package suppresses in every package.
        let scoped = parse(
            r#"{"version": 3, "findings": [
                {"id": "assertion_gap|src/lib.rs|f|a > b|0", "package": "pkg_b"},
                {"id": "assertion_gap|src/lib.rs|g|a > b|0"}
            ]}"#,
        )
        .unwrap();
        assert!(scoped.knows_in_package("pkg_b", &one));
        assert_eq!(
            scoped.check_in_package("pkg_a", &one),
            BaselineMatch::NotFound
        );
        assert_eq!(scoped.check_in_package("", &one), BaselineMatch::NotFound);
        for package in ["", "pkg_a", "pkg_b"] {
            assert!(scoped.knows_in_package(package, &other), "{package}");
        }
        // A finding without a name is not known by having none.
        assert!(
            !parse(&render(&[gap(1, "x", &[])]))
                .unwrap()
                .knows_in_package("", &gap(2, "y", &[]))
        );
        // A file of an earlier version lists fingerprints, and still works as it did.
        let old = serde_json::to_string(&[fingerprint(&one)]).unwrap();
        let baseline = parse(&old).unwrap();
        assert!(matches!(baseline, Baseline::Fingerprints(_)));
        assert!(baseline.knows_in_package("", &one) && baseline.knows_in_package("", &other));
        assert!(!baseline.knows_in_package("", &named("x", &["`a >= b`", "the negation"])));
        // Anything else is refused, with a later version said to be one.
        let later = parse(r#"{"version": 4, "findings": []}"#).unwrap_err();
        assert!(later.to_string().contains("version 4"), "{later}");
        for bad in [
            "{}",
            "3",
            r#"{"version": 2}"#,
            r#"{"version": 2, "findings": null}"#,
            r#"{"version": 2, "findings": [1]}"#,
            r#"{"version": 3, "findings": [1]}"#,
            r#"["a", 1]"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn fingerprints_ignore_position_but_not_content() {
        let base = fingerprint(&gap(10, "a > b", &["`a >= b`"]));
        assert_eq!(
            base,
            fingerprint(&gap(99, "a > b", &["`a >= b`"])),
            "moved code"
        );
        assert_ne!(base, fingerprint(&gap(10, "a > c", &["`a >= b`"])));
        assert_ne!(
            base,
            fingerprint(&gap(10, "a > b", &["`a >= b`", "`!(a > b)`"])),
            "a new survivor"
        );
        let input = Finding::InputGap {
            at: Location {
                file: "src/lib.rs".into(),
                line: 10,
                column: 5,
                code: "a > b".into(),
                ..Location::default()
            },
            survivors: vec!["`a >= b`".into()],
            survivor_count: 1,
            add_tests: vec![],
            observed: None,
            tests: vec![],
            verified: true,
            likely_equivalent: None,
        };
        assert_ne!(base, fingerprint(&input), "another kind of finding");
    }

    #[test]
    fn baseline_round_trip() {
        let path =
            std::env::temp_dir().join(format!("tmt-baseline-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut findings = vec![
            gap(1, "a > b", &["`a >= b`"]),
            gap(2, "x();", &["delete `x();`"]),
        ];
        for (index, finding) in findings.iter_mut().enumerate() {
            let Finding::AssertionGap { at, .. } = finding else {
                unreachable!()
            };
            at.id = format!("id-{index}-é\n");
            at.item = format!("fn_{index}");
        }
        findings.reverse();
        findings.push(findings[0].clone());
        write(&path, &findings).unwrap();
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["version"], 3);
        let entries = written["findings"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["id"], "id-0-é\n");
        assert_eq!(entries[0]["kind"], "assertion_gap");
        assert_eq!(entries[0]["file"], "src/lib.rs");
        assert_eq!(entries[0]["item"], "fn_0");
        assert_eq!(entries[0]["code"], "a > b");
        assert_eq!(entries[0]["survivors"], serde_json::json!(["`a >= b`"]));
        assert_eq!(entries[0]["reason"], "");
        assert_eq!(entries[1]["id"], "id-1-é\n");

        // Adding a reason in the file is preserved on subsequent `write` calls.
        let mut edited = written.clone();
        edited["findings"][0]["reason"] = serde_json::json!("equivalent in domain");
        std::fs::write(&path, serde_json::to_string_pretty(&edited).unwrap()).unwrap();
        write(&path, &findings).unwrap();
        let rewritten: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(rewritten["findings"][0]["reason"], "equivalent in domain");
        assert_eq!(rewritten["findings"][1]["reason"], "");

        let loaded = load(&path).unwrap();
        let Baseline::Ids {
            file_package,
            scoped,
            unscoped,
        } = &loaded
        else {
            panic!("expected Baseline::Ids");
        };
        assert_eq!(*file_package, None);
        assert!(scoped.is_empty());
        assert_eq!(
            unscoped.keys().cloned().collect::<BTreeSet<_>>(),
            ["id-0-é\n", "id-1-é\n"].map(str::to_string).into()
        );
        assert!(findings.iter().all(|f| loaded.knows_in_package("", f)));

        // Malformed existing baseline is never silently overwritten.
        let broken = r#"{"version": 3, "findings": [{"id": "id-0", "reasons": "typo"}]}"#;
        std::fs::write(&path, broken).unwrap();
        assert!(write(&path, &findings).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);

        std::fs::write(&path, "not json").unwrap();
        assert!(load(&path).is_err());
        assert!(write(&path, &findings).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json");
        std::fs::remove_file(&path).unwrap();
        assert!(load(&path).is_err());
    }

    #[test]
    fn baseline_accepts_legacy_strings_and_structured_entries_mixed() {
        let v2 = r#"{"version": 2, "findings": ["v2-id"]}"#;
        let parsed_v2 = parse(v2).unwrap();
        let Baseline::Ids {
            file_package,
            scoped,
            unscoped,
        } = parsed_v2
        else {
            panic!("expected Baseline::Ids");
        };
        assert_eq!(file_package, None);
        assert!(scoped.is_empty());
        assert_eq!(
            unscoped.keys().cloned().collect::<BTreeSet<_>>(),
            ["v2-id"].map(str::to_string).into()
        );

        let mixed = r#"{
  "version": 3,
  "findings": [
    "legacy-id",
    {
      "id": "structured-id",
      "kind": "input_gap",
      "file": "src/lib.rs",
      "code": "x > 0",
      "survivors": ["`x >= 0`"],
      "reason": "zero is unreachable"
    }
  ]
}"#;
        let parsed = parse_full(mixed).unwrap();
        let Baseline::Ids {
            file_package,
            scoped,
            unscoped,
        } = &parsed.baseline
        else {
            panic!("expected Baseline::Ids");
        };
        assert_eq!(*file_package, None);
        assert!(scoped.is_empty());
        assert_eq!(
            unscoped.keys().cloned().collect::<BTreeSet<_>>(),
            ["legacy-id", "structured-id"].map(str::to_string).into()
        );
        assert_eq!(
            parsed
                .legacy_reasons
                .get("structured-id")
                .map(String::as_str),
            Some("zero is unreachable")
        );
        assert!(!parsed.legacy_reasons.contains_key("legacy-id"));

        // Unknown fields in structured entries are rejected to catch typos like `reasons`.
        let typo = r#"{"version": 3, "findings": [{"id": "x", "reasons": "typo"}]}"#;
        assert!(parse(typo).is_err());
        let missing_id = r#"{"version": 3, "findings": [{"reason": "no id"}]}"#;
        assert!(parse(missing_id).is_err());
    }

    #[test]
    fn selective_ignore_comments() {
        let source = "\
fn f() {
    // tmt:ignore[input_gap] boundary is equivalent
    if a >= b { a } else { b }
    let x = 1; // tmt:ignore[assertion-gap, survivor]: intentional
    // tmt:ignore[input_gap] above
    let y = 2; // tmt:ignore[assertion_gap] inline
    // tmt:ignore[unknown_kind] should not suppress anything
    let z = 3;
    let empty = 4; // tmt:ignore[] empty list
    let unclosed = 5; // tmt:ignore[input_gap missing bracket
    let attached = 6; // tmt:ignore[input_gap]extra
}
";
        let ignores = line_ignores(source);
        // Line 2 & 3: input_gap only
        assert!(ignores[&3].matches_kind("input_gap"));
        assert!(!ignores[&3].matches_kind("assertion_gap"));
        assert!(!ignores[&3].matches_kind("survivor"));
        assert_eq!(ignores[&3].reason, "boundary is equivalent");

        // Line 4: hyphenated assertion-gap + survivor
        assert!(!ignores[&4].matches_kind("input_gap"));
        assert!(ignores[&4].matches_kind("assertion_gap"));
        assert!(ignores[&4].matches_kind("survivor"));
        assert_eq!(ignores[&4].reason, "intentional");

        // Line 6: merged from standalone line 5 + inline line 6
        assert!(ignores[&6].matches_kind("input_gap"));
        assert!(ignores[&6].matches_kind("assertion_gap"));
        assert!(!ignores[&6].matches_kind("survivor"));

        // Line 8: unknown kind matches nothing (safe side)
        assert!(!ignores[&8].matches_kind("input_gap"));
        assert!(!ignores[&8].matches_kind("assertion_gap"));
        assert!(!ignores[&8].matches_kind("survivor"));

        // Line 9: empty brackets match nothing (safe side)
        assert!(!ignores[&9].matches_kind("input_gap"));

        // Line 10 & 11: malformed syntax is not recognized
        assert!(!ignores.contains_key(&10));
        assert!(!ignores.contains_key(&11));

        // Legacy `ignored_lines` excludes kind-scoped directives.
        assert!(ignored_lines(source).is_empty());

        // Standalone + inline overlap: inline unscoped reason takes precedence.
        let overlap = "\
fn g() {
    // tmt:ignore above
    let a = 1; // tmt:ignore inline
    // tmt:ignore[input_gap] scoped above
    let b = 2; // tmt:ignore unscoped inline
}
";
        let legacy = ignored_lines(overlap);
        assert_eq!(legacy.get(&3).map(String::as_str), Some("inline"));
        assert_eq!(legacy.get(&5).map(String::as_str), Some("unscoped inline"));
    }

    #[test]
    fn ignore_comments() {
        let source = "\
fn f() {
    // tmt:ignore equivalent: both branches return the same
    if a >= b { a } else { b }
    let x = 1; // tmt:ignore
    let y = 2;
    let z = 3;
    let w = 4; // tmt:ignore: with a colon
    // tmt:ignored is another word
    // not tmt:ignore here? it is: tmt:ignore must start the comment
    let url = \"http://tmt:ignore reason\";
    let ok = \"https://example.com\"; // tmt:ignore after url
    let raw = r#\"// tmt:ignore inside raw string\"#;
    /* // tmt:ignore inside block comment */
    let ch = '\"'; // tmt:ignore after quote char
    let quotes = ['\\'', '\"'];
    let fake = \"// tmt:ignore fake after escaped quote\";
    let real = 5; // tmt:ignore after escaped quote
}
";
        let ignored = ignored_lines(source);
        assert_eq!(
            ignored.keys().copied().collect::<Vec<_>>(),
            [2, 3, 4, 7, 11, 14, 17]
        );
        assert_eq!(ignored[&7], "with a colon");
        assert_eq!(ignored[&2], "equivalent: both branches return the same");
        assert_eq!(ignored[&3], "equivalent: both branches return the same");
        assert_eq!(ignored[&4], "");
        assert_eq!(ignored[&11], "after url");
        assert_eq!(ignored[&14], "after quote char");
        assert_eq!(ignored[&17], "after escaped quote");
        assert!(ignored_lines("").is_empty());
    }

    #[test]
    fn suggest_ignore_scope_matches_typos_and_preserves_column() {
        assert_eq!(
            suggest_ignore_scope("input_gaps"),
            Some("input_gap".to_string())
        );
        assert_eq!(
            suggest_ignore_scope("assertion"),
            Some("assertion_gap".to_string())
        );
        assert_eq!(
            suggest_ignore_scope("survivr@18"),
            Some("survivor@18".to_string())
        );
        assert_eq!(
            suggest_ignore_scope("input-gaps@42"),
            Some("input_gap@42".to_string())
        );
        assert_eq!(suggest_ignore_scope("input_gap"), None);
        assert_eq!(suggest_ignore_scope("completely_unrelated_xyz"), None);
        assert_eq!(suggest_ignore_scope("@0"), None);
        assert_eq!(suggest_ignore_scope("input_gaps@0"), None);
        assert_eq!(suggest_ignore_scope(""), None);
    }

    #[test]
    fn dogfooding_v024_pict_matrix() {
        let dir =
            std::env::temp_dir().join(format!("tmt-baseline-pict-v024-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let make_finding = |id: &str, file: &str, code: &str, survivors: &[&str]| {
            let mut f = gap(10, code, survivors);
            let Finding::AssertionGap { at, .. } = &mut f else {
                unreachable!()
            };
            at.id = id.to_string();
            at.file = file.to_string();
            f
        };

        let table = include_str!("../tests/data/dogfooding_v024.tsv");
        let mut rows = 0usize;
        for (idx, row) in table.lines().skip(1).enumerate() {
            let cols: Vec<&str> = row.split('\t').collect();
            if cols.len() < 4 {
                continue;
            }
            rows += 1;
            let (scope_kind, eval_state, existing_match, _runner_exit) =
                (cols[0], cols[1], cols[2], cols[3]);

            let path = dir.join(format!("case-{idx}.json"));
            let f_main = make_finding(
                "assertion_gap|src/lib.rs|f|a < b|0",
                "src/lib.rs",
                "a < b",
                &["`a <= b`"],
            );
            let f_other = make_finding(
                "assertion_gap|src/other.rs|g|x > 0|0",
                "src/other.rs",
                "x > 0",
                &["`x >= 0`"],
            );

            // Seed baseline according to `existing_match`.
            if existing_match == "legacy_no_survivors" {
                std::fs::write(
                    &path,
                    r#"{"version": 2, "findings": ["assertion_gap|src/lib.rs|f|a < b|0", "assertion_gap|src/other.rs|g|x > 0|0"]}"#,
                )
                .unwrap();
            } else if existing_match != "absent" {
                write_scoped(
                    &path,
                    "pkg",
                    "",
                    &[f_main.clone(), f_other.clone()],
                    None,
                    Some("pkg"),
                )
                .unwrap();
            }

            // Verify matching behaviour.
            if existing_match != "absent" {
                let loaded = load(&path).unwrap();
                let candidate = if existing_match == "new_survivor" {
                    make_finding(
                        "assertion_gap|src/lib.rs|f|a < b|0",
                        "src/lib.rs",
                        "a < b",
                        &["false"],
                    )
                } else {
                    f_main.clone()
                };
                match existing_match {
                    "same_survivors" | "legacy_no_survivors" => {
                        assert_eq!(
                            loaded.check_in_package("pkg", &candidate),
                            BaselineMatch::Suppressed,
                            "row {idx}: {row}"
                        );
                    }
                    "new_survivor" => {
                        assert!(
                            matches!(
                                loaded.check_in_package("pkg", &candidate),
                                BaselineMatch::Mismatched { ref reason } if reason.contains("false")
                            ),
                            "row {idx}: {row}"
                        );
                    }
                    _ => unreachable!(),
                }
            }

            // Verify partial / incomplete preservation and accurate `preserved` count.
            if eval_state != "interrupted"
                && existing_match != "absent"
                && existing_match != "legacy_no_survivors"
            {
                let mut line_scope = crate::scope::Scope::default();
                line_scope.add("src/lib.rs", (10, 10));
                let preserve_all = matches!(scope_kind, "test_filter" | "shard")
                    || matches!(eval_state, "partial_timeout" | "no_mutants_executed");
                let partial = if scope_kind == "line_scope" {
                    Some(PartialScope {
                        scope: Some(&line_scope),
                        exclude_files: &[],
                        exclude_base_dir: None,
                        exclude_allowed_root: None,
                        preserve_all_existing: preserve_all,
                    })
                } else if preserve_all {
                    Some(PartialScope {
                        scope: None,
                        exclude_files: &[],
                        exclude_base_dir: None,
                        exclude_allowed_root: None,
                        preserve_all_existing: true,
                    })
                } else {
                    None
                };
                let summary = write_scoped(
                    &path,
                    "pkg",
                    "",
                    std::slice::from_ref(&f_main),
                    partial.as_ref(),
                    Some("pkg"),
                )
                .unwrap();
                if partial.is_some() {
                    // `f_main` was re-detected, so only `f_other` counts as preserved out of scope.
                    assert_eq!(summary.preserved, 1, "row {idx}: {row}");
                    assert_eq!(summary.removed, 0, "row {idx}: {row}");
                    assert_eq!(summary.written, 2, "row {idx}: {row}");
                } else {
                    assert_eq!(summary.preserved, 0, "row {idx}: {row}");
                    assert_eq!(summary.removed, 1, "row {idx}: {row}");
                    assert_eq!(summary.written, 1, "row {idx}: {row}");
                }
            }
        }
        assert!(rows >= 8, "expected at least the 8 mandatory seed rows");

        // Partial update preserves previously accepted survivors on the same finding ID.
        let shard_path = dir.join("shard-merge.json");
        let both = make_finding(
            "assertion_gap|src/lib.rs|f|a < b|0",
            "src/lib.rs",
            "a < b",
            &["`a <= b`", "`a != b`"],
        );
        write_scoped(
            &shard_path,
            "pkg",
            "",
            std::slice::from_ref(&both),
            None,
            Some("pkg"),
        )
        .unwrap();
        let partial_one = make_finding(
            "assertion_gap|src/lib.rs|f|a < b|0",
            "src/lib.rs",
            "a < b",
            &["`a <= b`"],
        );
        let partial_scope = PartialScope {
            scope: None,
            exclude_files: &[],
            exclude_base_dir: None,
            exclude_allowed_root: None,
            preserve_all_existing: true,
        };
        write_scoped(
            &shard_path,
            "pkg",
            "",
            std::slice::from_ref(&partial_one),
            Some(&partial_scope),
            Some("pkg"),
        )
        .unwrap();
        let reloaded = load(&shard_path).unwrap();
        assert_eq!(
            reloaded.check_in_package("pkg", &both),
            BaselineMatch::Suppressed
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn partial_scope_exclude_files_treats_existing_literal_path_literally() {
        let dir = std::env::temp_dir().join(format!(
            "tmt-baseline-literal-exclude-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/rule?.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(dir.join("src/rule1.rs"), "pub fn b() {}\n").unwrap();

        let make_finding = |id: &str, file: &str, code: &str, survivors: &[&str]| {
            let mut f = gap(10, code, survivors);
            let Finding::AssertionGap { at, .. } = &mut f else {
                unreachable!()
            };
            at.id = id.to_string();
            at.file = file.to_string();
            f
        };

        let baseline_path = dir.join("baseline.json");
        let f_q = make_finding(
            "assertion_gap|src/rule?.rs|a|x > 0|0",
            "src/rule?.rs",
            "x > 0",
            &["`x >= 0`"],
        );
        let f_1 = make_finding(
            "assertion_gap|src/rule1.rs|b|y > 0|0",
            "src/rule1.rs",
            "y > 0",
            &["`y >= 0`"],
        );
        write_scoped(
            &baseline_path,
            "pkg",
            "",
            &[f_q.clone(), f_1.clone()],
            None,
            Some("pkg"),
        )
        .unwrap();

        // Excluding literal `src/rule?.rs` preserves its entry, while `src/rule1.rs`
        // was in scope and resolved (0 findings), so its entry is pruned.
        let excludes = vec!["src/rule?.rs".to_string()];
        let partial = PartialScope {
            scope: None,
            exclude_files: &excludes,
            exclude_base_dir: Some(&dir),
            exclude_allowed_root: Some(&dir),
            preserve_all_existing: false,
        };
        let summary =
            write_scoped(&baseline_path, "pkg", "", &[], Some(&partial), Some("pkg")).unwrap();
        assert_eq!(summary.preserved, 1);
        assert_eq!(summary.removed, 1);
        assert_eq!(summary.written, 1);

        let reloaded = load(&baseline_path).unwrap();
        assert_eq!(
            reloaded.check_in_package("pkg", &f_q),
            BaselineMatch::Suppressed
        );
        assert_eq!(
            reloaded.check_in_package("pkg", &f_1),
            BaselineMatch::NotFound
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_paths_never_leave_the_workspace_root() {
        let within = |base: &str, rel: &str| {
            normalize_within_root(Path::new(base), Path::new(rel))
                .map(|path| path.to_string_lossy().replace('\\', "/"))
        };
        assert_eq!(
            within("crates/a", "src/lib.rs").as_deref(),
            Some("crates/a/src/lib.rs")
        );
        assert_eq!(
            within("crates/a", "../shared.rs").as_deref(),
            Some("crates/shared.rs")
        );
        assert_eq!(
            within("crates/a", "./src/../lib.rs").as_deref(),
            Some("crates/a/lib.rs")
        );
        assert_eq!(within("", "src/lib.rs").as_deref(), Some("src/lib.rs"));
        assert_eq!(within("crates/a", "../../x.rs").as_deref(), Some("x.rs"));
        for (base, rel) in [
            ("", "../x.rs"),
            ("", "../../x.rs"),
            ("crates/a", "../../../x.rs"),
            ("crates/a", "../../../../crates/a/x.rs"),
            ("", "/abs/x.rs"),
        ] {
            assert_eq!(within(base, rel), None, "{base} + {rel}");
        }
        assert_eq!(
            workspace_file("crates/a", "../shared.rs").as_deref(),
            Some("crates/shared.rs")
        );
        // A second `..` above the root must not cancel the first.
        assert_eq!(workspace_file("", "../../x.rs"), None);
    }

    /// An entry whose file lies outside the workspace is not in any line scope: a scope
    /// over the workspace file of the same name must not prune it.
    #[test]
    fn a_partial_write_keeps_entries_of_files_outside_the_workspace() {
        let dir = fresh_dir("outside-root");
        let path = dir.join("baseline.json");
        std::fs::write(
            &path,
            r#"{"version": 3, "findings": [{"id": "outside", "package": "pkg", "file": "../../x.rs", "reason": "kept"}]}"#,
        )
        .unwrap();
        let mut scope = crate::scope::Scope::default();
        scope.add_whole_file("x.rs");
        let partial = PartialScope {
            scope: Some(&scope),
            exclude_files: &[],
            exclude_base_dir: None,
            exclude_allowed_root: None,
            preserve_all_existing: false,
        };
        let summary = write_scoped(&path, "pkg", "", &[], Some(&partial), Some("pkg")).unwrap();
        assert_eq!((summary.preserved, summary.removed), (1, 0));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"kept\""), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The entries a baseline file holds, as `(package, id, reason)`, and its top-level package.
    fn entries_of(path: &Path) -> (BTreeSet<(String, String, String)>, Option<String>) {
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let entries = raw["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                let field = |name: &str| entry[name].as_str().unwrap_or_default().to_string();
                (field("package"), field("id"), field("reason"))
            })
            .collect();
        (entries, raw["package"].as_str().map(str::to_string))
    }

    /// Rewriting a baseline for one package keeps what belongs to other packages, and
    /// what may belong to them: entries without a package in a file that the members of
    /// a workspace may share. Their reasons stay with them, and a file that still holds
    /// them is not pinned to the package written.
    #[test]
    fn rewriting_a_baseline_for_one_package_keeps_other_packages_entries_and_reasons() {
        let table = include_str!("../tests/data/baseline-write.pict.tsv");
        let mut lines = table.lines();
        assert_eq!(
            lines.next(),
            Some("Scope\tEntry\tSelection\tMembers\tDetected")
        );
        let dir = fresh_dir("write-pict");
        let mut rows = 0;
        for (index, row) in lines.enumerate() {
            let cols: Vec<&str> = row.split('\t').collect();
            let [scope_kind, entry, selection, members, detected] = cols[..] else {
                panic!("row {index}: {row}");
            };
            rows += 1;
            let path = dir.join(format!("row-{index}.json"));
            let existing = match entry {
                "OwnScoped" => {
                    r#"{"version": 3, "findings": [{"id": "e", "package": "pkg_a", "file": "src/lib.rs", "reason": "R"}]}"#
                }
                "OtherScoped" => {
                    r#"{"version": 3, "findings": [{"id": "e", "package": "pkg_b", "file": "src/lib.rs", "reason": "R"}]}"#
                }
                "UnscopedV2" => r#"{"version": 2, "findings": ["e"]}"#,
                "UnscopedV3Reason" => {
                    r#"{"version": 3, "findings": [{"id": "e", "file": "src/lib.rs", "reason": "R"}]}"#
                }
                other => panic!("Entry {other}"),
            };
            std::fs::write(&path, existing).unwrap();
            let mut findings = vec![finding_with_id("f")];
            if detected == "Yes" {
                findings.push(finding_with_id("e"));
            }
            let mut lines_scope = crate::scope::Scope::default();
            lines_scope.add_whole_file("src/lib.rs");
            let partial = match scope_kind {
                "Full" => None,
                "PartialLines" => Some(PartialScope {
                    scope: Some(&lines_scope),
                    exclude_files: &[],
                    exclude_base_dir: None,
                    exclude_allowed_root: None,
                    preserve_all_existing: false,
                }),
                "PartialAll" => Some(PartialScope {
                    scope: None,
                    exclude_files: &[],
                    exclude_base_dir: None,
                    exclude_allowed_root: None,
                    preserve_all_existing: true,
                }),
                other => panic!("Scope {other}"),
            };
            let target = WriteTarget {
                single_package: (selection == "Package").then_some("pkg_a"),
                sole_member: members == "Sole",
            };
            let summary =
                write_scoped_for(&path, "pkg_a", "", &findings, partial.as_ref(), target).unwrap();

            // What must be there afterwards, worked out from the rules alone.
            let s = |text: &str| text.to_string();
            let reason = if entry == "UnscopedV2" { "" } else { "R" };
            let mut expected = BTreeSet::from([(s("pkg_a"), s("f"), s(""))]);
            let unscoped = entry.starts_with("Unscoped");
            // Entries without a package are this package's only where it is alone.
            let ours = members == "Sole";
            match entry {
                "OtherScoped" => {
                    expected.insert((s("pkg_b"), s("e"), s(reason)));
                }
                "OwnScoped" if detected == "No" && scope_kind != "PartialAll" => {}
                "OwnScoped" => {
                    expected.insert((s("pkg_a"), s("e"), s(reason)));
                }
                _ if unscoped && !ours => {
                    expected.insert((s(""), s("e"), s(reason)));
                }
                // Moved to this package when found again; resolved by a full analysis,
                // and kept by a partial one, when not.
                _ if detected == "No" && scope_kind != "Full" => {
                    expected.insert((s(""), s("e"), s(reason)));
                }
                _ => {}
            }
            if detected == "Yes" {
                // A reason follows the finding from the entry it matched, but not from
                // another package's entry.
                let inherited = if entry == "OtherScoped" { "" } else { reason };
                expected.insert((s("pkg_a"), s("e"), s(inherited)));
            }
            let pinned = (selection == "Package"
                && expected.iter().all(|(package, _, _)| package == "pkg_a"))
            .then(|| s("pkg_a"));
            let ctx = format!("row {index}: {row}");
            assert_eq!(
                entries_of(&path),
                (expected.clone(), pinned.clone()),
                "{ctx}"
            );
            // The existing entry is counted once: preserved where it stays as it was,
            // removed where it is gone without being found again (a finding found again
            // is written anew, moved to this package where it had none).
            let stays = expected
                .iter()
                .any(|(package, id, _)| id == "e" && package != "pkg_a")
                || (entry == "OwnScoped" && detected == "No" && scope_kind == "PartialAll");
            let gone = detected == "No" && !stays;
            assert_eq!(
                (summary.preserved, summary.removed, summary.written),
                (usize::from(stays), usize::from(gone), expected.len()),
                "{ctx}"
            );

            // The other package can still use the file, and is still told about `e` only
            // where an entry it can use remains.
            let loaded = load(&path).unwrap();
            assert_eq!(
                loaded.validate_for_package("pkg_b", &path).is_ok(),
                pinned.is_none(),
                "{ctx}"
            );
            let for_b = expected
                .iter()
                .any(|(package, id, _)| id == "e" && (package.is_empty() || package == "pkg_b"));
            assert_eq!(
                loaded.knows_in_package("pkg_b", &finding_with_id("e")),
                for_b,
                "{ctx}"
            );
        }
        assert!(rows >= 24, "{rows} rows");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The case of the review: a v2 baseline shared by the members of a workspace,
    /// rewritten by a full analysis of one of them.
    #[test]
    fn a_full_analysis_of_one_member_keeps_a_shared_v2_baseline_usable_by_the_others() {
        let dir = fresh_dir("shared-v2");
        let path = dir.join("shared.json");
        std::fs::write(&path, r#"{"version": 2, "findings": ["id-a", "id-b"]}"#).unwrap();
        let target = WriteTarget {
            single_package: Some("pkg_a"),
            sole_member: false,
        };
        write_scoped_for(&path, "pkg_a", "", &[finding_with_id("id-a")], None, target).unwrap();
        let loaded = load(&path).unwrap();
        loaded.validate_for_package("pkg_b", &path).unwrap();
        assert!(loaded.knows_in_package("pkg_b", &finding_with_id("id-b")));
        assert!(loaded.knows_in_package("pkg_a", &finding_with_id("id-a")));
        let (entries, package) = entries_of(&path);
        assert_eq!(package, None);
        assert!(
            entries.contains(&("".into(), "id-b".into(), "".into())),
            "{entries:?}"
        );
        // The same through the API that knows nothing of the workspace.
        std::fs::write(
            &path,
            r#"{"version": 3, "findings": [{"id": "id-b", "reason": "kept"}]}"#,
        )
        .unwrap();
        write_scoped(
            &path,
            "pkg_a",
            "",
            &[finding_with_id("id-a")],
            None,
            Some("pkg_a"),
        )
        .unwrap();
        let (entries, package) = entries_of(&path);
        assert_eq!(package, None);
        assert!(
            entries.contains(&("".into(), "id-b".into(), "kept".into())),
            "{entries:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Replacing a baseline keeps the permissions the user gave it, read-only included.
    #[cfg(unix)]
    #[test]
    fn rewriting_a_baseline_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = fresh_dir("mode");
        let path = dir.join("baseline.json");
        write_scoped(&path, "pkg", "", &[], None, Some("pkg")).unwrap();
        // A new baseline has the mode any new file has.
        let plain = dir.join("plain");
        std::fs::write(&plain, "").unwrap();
        let mode_of = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode_of(&path), mode_of(&plain));
        for mode in [0o600, 0o640, 0o444] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            write_scoped(&path, "pkg", "", &[finding_with_id("x")], None, Some("pkg")).unwrap();
            let after = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
            assert_eq!(after, mode, "{mode:o}");
            assert!(std::fs::read_to_string(&path).unwrap().contains("\"x\""));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn whole_file_scope(file: &str) -> crate::scope::Scope {
        let mut scope = crate::scope::Scope::default();
        scope.add_whole_file(file);
        scope
    }

    /// Entries that share a package and an ID but accept different survivors are each
    /// kept, with their own reasons, when they are preserved.
    #[test]
    fn preserved_entries_with_one_id_keep_each_guard_and_reason() {
        let dir = fresh_dir("same-id");
        let path = dir.join("baseline.json");
        let entries = r#"{"version": 3, "findings": [
            {"id": "e", "survivors": ["`x >= 0`"], "reason": "first"},
            {"id": "e", "survivors": ["`x > 1`"], "reason": "second"},
            {"id": "o", "package": "pkg_b", "survivors": ["`x >= 0`"], "reason": "b first"},
            {"id": "o", "package": "pkg_b", "survivors": ["`x > 1`"], "reason": "b second"}
        ]}"#;
        std::fs::write(&path, entries).unwrap();
        let summary = write_scoped(
            &path,
            "pkg_a",
            "",
            &[finding_with_id("f")],
            None,
            Some("pkg_a"),
        )
        .unwrap();
        // Counted by entry, as the summary says them: two IDs with two entries each.
        assert_eq!((summary.preserved, summary.removed), (4, 0));
        let (kept, _) = entries_of(&path);
        for (package, id, reason) in [
            ("", "e", "first"),
            ("", "e", "second"),
            ("pkg_b", "o", "b first"),
            ("pkg_b", "o", "b second"),
        ] {
            assert!(
                kept.contains(&(package.into(), id.into(), reason.into())),
                "{kept:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// In a workspace of one, a partial run that moves an entry without a package to the
    /// package keeps the survivors the entry accepted, as it does for the package's own.
    #[test]
    fn a_partial_run_moving_an_entry_to_its_package_keeps_its_survivors() {
        let dir = fresh_dir("migrate-partial");
        let path = dir.join("baseline.json");
        std::fs::write(
            &path,
            r#"{"version": 3, "findings": [{"id": "e", "kind": "assertion_gap", "file": "src/lib.rs", "code": "x > 0", "survivors": ["`x >= 0`", "`x > 1`"], "reason": "kept"}]}"#,
        )
        .unwrap();
        let partial = PartialScope {
            scope: None,
            exclude_files: &[],
            exclude_base_dir: None,
            exclude_allowed_root: None,
            preserve_all_existing: true,
        };
        let target = WriteTarget {
            single_package: Some("pkg_a"),
            sole_member: true,
        };
        write_scoped_for(
            &path,
            "pkg_a",
            "",
            &[finding_with_id("e")],
            Some(&partial),
            target,
        )
        .unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let findings = raw["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1, "{raw:#}");
        assert_eq!(findings[0]["package"], "pkg_a");
        assert_eq!(findings[0]["reason"], "kept");
        assert_eq!(
            findings[0]["survivors"],
            serde_json::json!(["`x >= 0`", "`x > 1`"])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// In a workspace of one, a partial run that finds another survivor at the place of an
    /// entry without a package takes that entry along: left behind, the package's new
    /// entry would decide alone, and the survivor accepted before would be new again.
    #[test]
    fn a_partial_run_that_finds_another_survivor_keeps_the_one_accepted_without_a_package() {
        let dir = fresh_dir("migrate-partial-other-survivor");
        let path = dir.join("baseline.json");
        std::fs::write(
            &path,
            r#"{"version": 3, "findings": [{"id": "e", "kind": "assertion_gap", "file": "src/lib.rs", "code": "x > 0", "survivors": ["`x > 1`"], "reason": "kept"}]}"#,
        )
        .unwrap();
        let partial = PartialScope {
            scope: None,
            exclude_files: &[],
            exclude_base_dir: None,
            exclude_allowed_root: None,
            preserve_all_existing: true,
        };
        let target = WriteTarget {
            single_package: Some("pkg_a"),
            sole_member: true,
        };
        let found = finding_with_id("e");
        assert_eq!(found.survivors(), ["`x >= 0`"]);
        write_scoped_for(&path, "pkg_a", "", &[found], Some(&partial), target).unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let findings = raw["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1, "{raw:#}");
        assert_eq!(findings[0]["package"], "pkg_a");
        assert_eq!(findings[0]["reason"], "kept");
        assert_eq!(
            findings[0]["survivors"],
            serde_json::json!(["`x > 1`", "`x >= 0`"])
        );
        // The survivor accepted before is still accepted for the package.
        let mut earlier = finding_with_id("e");
        let Finding::AssertionGap { survivors, .. } = &mut earlier else {
            unreachable!()
        };
        *survivors = vec!["`x > 1`".into()];
        let baseline = parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(baseline.knows_in_package("pkg_a", &earlier));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Where the package has an entry of its own, an entry without a package for the same
    /// place accepted nothing for it: a partial run that finds another survivor does not
    /// take that entry's survivors into the package's.
    #[test]
    fn a_partial_run_does_not_accept_what_an_entry_without_a_package_was_hiding() {
        let dir = fresh_dir("migrate-partial-shadowed");
        let path = dir.join("baseline.json");
        std::fs::write(
            &path,
            r#"{"version": 3, "findings": [
                {"id": "e", "package": "pkg_a", "kind": "assertion_gap", "file": "src/lib.rs", "code": "x > 0", "survivors": ["`x > 2`"]},
                {"id": "e", "kind": "assertion_gap", "file": "src/lib.rs", "code": "x > 0", "survivors": ["`x > 1`"]},
                {"id": "e", "kind": "assertion_gap", "file": "src/lib.rs", "code": "x > 0", "survivors": ["`x >= 0`", "`x > 3`"]}
            ]}"#,
        )
        .unwrap();
        let partial = PartialScope {
            scope: None,
            exclude_files: &[],
            exclude_base_dir: None,
            exclude_allowed_root: None,
            preserve_all_existing: true,
        };
        let target = WriteTarget {
            single_package: Some("pkg_a"),
            sole_member: true,
        };
        write_scoped_for(
            &path,
            "pkg_a",
            "",
            &[finding_with_id("e")],
            Some(&partial),
            target,
        )
        .unwrap();
        let baseline = parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let with = |survivor: &str| {
            let mut finding = finding_with_id("e");
            let Finding::AssertionGap { survivors, .. } = &mut finding else {
                unreachable!()
            };
            *survivors = vec![survivor.into()];
            finding
        };
        assert!(baseline.knows_in_package("pkg_a", &with("`x > 2`")));
        assert!(baseline.knows_in_package("pkg_a", &with("`x >= 0`")));
        assert!(!baseline.knows_in_package("pkg_a", &with("`x > 1`")));
        // Nor those of a hidden entry that accepts what was found.
        assert!(!baseline.knows_in_package("pkg_a", &with("`x > 3`")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two findings at one place share an ID: the baseline written from them knows both.
    #[test]
    fn two_findings_at_one_place_are_both_known_to_the_baseline_written() {
        let dir = fresh_dir("two-findings-one-id");
        let path = dir.join("baseline.json");
        let with = |survivor: &str| {
            let mut finding = finding_with_id("e");
            let Finding::AssertionGap { survivors, .. } = &mut finding else {
                unreachable!()
            };
            *survivors = vec![survivor.into()];
            finding
        };
        let target = WriteTarget {
            single_package: Some("pkg_a"),
            sole_member: true,
        };
        write_scoped_for(
            &path,
            "pkg_a",
            "",
            &[with("drop the lower bound"), with("drop the upper bound")],
            None,
            target,
        )
        .unwrap();
        let baseline = parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(baseline.knows_in_package("pkg_a", &with("drop the lower bound")));
        assert!(baseline.knows_in_package("pkg_a", &with("drop the upper bound")));
        assert!(!baseline.knows_in_package("pkg_a", &with("another")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A finding found again replaces the package's entry for its place only: another
    /// entry under the same ID for another place (a distinct guard, outside what a
    /// partial run evaluated) stays, with its reason.
    #[test]
    fn a_finding_found_again_leaves_the_guard_of_another_place_under_its_id() {
        let dir = fresh_dir("distinct-guard-kept");
        let path = dir.join("baseline.json");
        std::fs::write(
            &path,
            r#"{"version": 3, "findings": [
                {"id": "e", "package": "pkg_a", "kind": "assertion_gap", "file": "src/lib.rs", "code": "x > 0", "survivors": ["`x >= 0`"]},
                {"id": "e", "package": "pkg_a", "kind": "assertion_gap", "file": "src/other.rs", "code": "y > 0", "survivors": ["`y >= 0`"], "reason": "elsewhere"}
            ]}"#,
        )
        .unwrap();
        let partial = PartialScope {
            scope: None,
            exclude_files: &[],
            exclude_base_dir: None,
            exclude_allowed_root: None,
            preserve_all_existing: true,
        };
        let target = WriteTarget {
            single_package: Some("pkg_a"),
            sole_member: false,
        };
        write_scoped_for(
            &path,
            "pkg_a",
            "",
            &[finding_with_id("e")],
            Some(&partial),
            target,
        )
        .unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let mut kept: Vec<(String, String)> = raw["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                (
                    entry["file"].as_str().unwrap().to_string(),
                    entry["reason"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        kept.sort();
        assert_eq!(
            kept,
            [
                // No reason of its own: not the other place's either.
                ("src/lib.rs".to_string(), String::new()),
                ("src/other.rs".to_string(), "elsewhere".to_string()),
            ],
            "{raw:#}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The entry a package's own run recorded decides for that package: an entry without
    /// a package (kept for the others) does not hide a survivor the package's entry does
    /// not accept.
    #[test]
    fn a_packages_own_entry_takes_precedence_over_one_without_a_package() {
        let baseline = parse(
            r#"{"version": 3, "findings": [
                "e",
                {"id": "e", "package": "pkg_a", "survivors": ["`x >= 0`"]}
            ]}"#,
        )
        .unwrap();
        let mut grown = finding_with_id("e");
        let Finding::AssertionGap { survivors, .. } = &mut grown else {
            unreachable!()
        };
        survivors.push("`x > 1`".into());
        assert!(matches!(
            baseline.check_in_package("pkg_a", &grown),
            BaselineMatch::Mismatched { ref reason } if reason.contains("`x > 1`")
        ));
        assert!(baseline.knows_in_package("pkg_a", &finding_with_id("e")));
        assert!(baseline.knows_in_package("pkg_b", &grown));
    }

    /// An entry written before paths leaving the root were refused can carry a workspace
    /// path that cancelled the `..`: the package-relative file decides.
    #[test]
    fn a_stored_workspace_path_does_not_bring_an_outside_file_into_scope() {
        let dir = fresh_dir("stored-outside");
        let path = dir.join("baseline.json");
        std::fs::write(
            &path,
            r#"{"version": 3, "findings": [
                {"id": "outside", "package": "pkg", "file": "../../x.rs", "workspace_file": "x.rs", "reason": "kept"},
                {"id": "inside", "package": "pkg", "file": "x.rs", "workspace_file": "x.rs"}
            ]}"#,
        )
        .unwrap();
        let scope = whole_file_scope("x.rs");
        let partial = PartialScope {
            scope: Some(&scope),
            exclude_files: &[],
            exclude_base_dir: None,
            exclude_allowed_root: None,
            preserve_all_existing: false,
        };
        let summary = write_scoped(&path, "pkg", "", &[], Some(&partial), Some("pkg")).unwrap();
        assert_eq!((summary.preserved, summary.removed), (1, 1));
        let (kept, _) = entries_of(&path);
        assert_eq!(
            kept,
            BTreeSet::from([("pkg".into(), "outside".into(), "kept".into())])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A workspace of one whose baseline records another package as well is shared: its
    /// entries without a package are kept.
    #[test]
    fn entries_without_a_package_stay_where_the_file_names_another_package() {
        let dir = fresh_dir("sole-shared");
        let path = dir.join("baseline.json");
        std::fs::write(
            &path,
            r#"{"version": 3, "findings": [{"id": "b", "package": "pkg_b"}, {"id": "e", "reason": "R"}]}"#,
        )
        .unwrap();
        let target = WriteTarget {
            single_package: Some("pkg_a"),
            sole_member: true,
        };
        write_scoped_for(&path, "pkg_a", "", &[finding_with_id("f")], None, target).unwrap();
        let (kept, package) = entries_of(&path);
        assert_eq!(package, None);
        assert!(
            kept.contains(&("".into(), "e".into(), "R".into())),
            "{kept:?}"
        );
        assert!(
            kept.contains(&("pkg_b".into(), "b".into(), "".into())),
            "{kept:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fresh_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tmt-baseline-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn finding_with_id(id: &str) -> Finding {
        let mut finding = gap(10, "x > 0", &["`x >= 0`"]);
        let Finding::AssertionGap { at, .. } = &mut finding else {
            unreachable!()
        };
        at.id = id.to_string();
        finding
    }

    /// The baseline lives in the user's source tree: a lock file beside it would show
    /// in `git status` and be copied into the next working copy.
    #[cfg(unix)]
    #[test]
    fn writing_a_baseline_leaves_nothing_but_the_baseline_in_its_directory() {
        let dir = fresh_dir("no-lock-file");
        let baseline_path = dir.join("baseline.json");
        for id in ["first", "second"] {
            write_scoped(
                &baseline_path,
                "pkg",
                "",
                &[finding_with_id(id)],
                None,
                Some("pkg"),
            )
            .unwrap();
        }
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["baseline.json"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_baseline_is_locked_against_a_second_writer_until_the_first_is_done() {
        let dir = fresh_dir("exclusive");
        let baseline_path = dir.join("baseline.json");
        let first = BaselineWriteLock::try_acquire(&baseline_path)
            .unwrap()
            .expect("nobody else has the lock");
        assert!(
            BaselineWriteLock::try_acquire(&baseline_path)
                .unwrap()
                .is_none(),
            "a second writer must wait while the first holds the lock"
        );
        drop(first);
        assert!(
            BaselineWriteLock::try_acquire(&baseline_path)
                .unwrap()
                .is_some()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Writers that name the baseline through different paths still meet at one lock.
    #[cfg(unix)]
    #[test]
    fn a_baseline_reached_through_a_linked_directory_has_the_same_lock() {
        let dir = fresh_dir("linked");
        std::fs::create_dir(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        let held = BaselineWriteLock::try_acquire(&dir.join("real/baseline.json"))
            .unwrap()
            .expect("nobody else has the lock");
        assert!(
            BaselineWriteLock::try_acquire(&dir.join("link/baseline.json"))
                .unwrap()
                .is_none()
        );
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A 0.25.2 writer locks `.<name>.tmt-lock` beside the baseline and leaves it there.
    /// Where that file is, a writer waits for its lock too (and never creates it).
    #[cfg(unix)]
    #[test]
    fn a_writer_waits_for_the_lock_file_an_older_version_left_beside_the_baseline() {
        let dir = fresh_dir("old-writer");
        let baseline_path = dir.join("baseline.json");
        let sidecar = dir.join(".baseline.json.tmt-lock");
        let old_writer = crate::work_lock::acquire(&sidecar).unwrap();
        assert!(
            BaselineWriteLock::try_acquire(&baseline_path)
                .unwrap()
                .is_none(),
            "a writer of 0.25.2 holds the lock beside the baseline"
        );
        drop(old_writer);
        let held = BaselineWriteLock::try_acquire(&baseline_path)
            .unwrap()
            .expect("nobody else has the lock");
        // And an older writer now waits for this one.
        let old_writer = std::fs::File::open(&sidecar).unwrap();
        assert!(crate::work_lock::contended(
            &crate::work_lock::lock_open_file(&old_writer).unwrap_err()
        ));
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whether a writer locks the directory or a file beside the baseline must not depend
    /// on what that writer may do: one that cannot read the directory does not take
    /// another lock than the others, it fails.
    #[cfg(unix)]
    #[test]
    fn a_writer_that_cannot_open_the_directory_does_not_take_another_lock() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh_dir("unreadable");
        let inner = dir.join("inner");
        std::fs::create_dir(&inner).unwrap();
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o300)).unwrap();
        // As a user that may read everything, there is nothing to test.
        if std::fs::File::open(&inner).is_err() {
            let baseline_path = inner.join("baseline.json");
            assert!(BaselineWriteLock::try_acquire(&baseline_path).is_err());
            assert!(!inner.join(".baseline.json.tmt-lock").exists());
        }
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A run stopped by a signal while it waits for the lock, or just after it got it,
    /// writes nothing.
    #[test]
    fn a_writer_interrupted_while_it_waits_for_the_lock_writes_nothing() {
        let dir = fresh_dir("interrupted");
        let baseline_path = dir.join("baseline.json");
        let other = BaselineWriteLock::try_acquire(&baseline_path)
            .unwrap()
            .expect("nobody else has the lock");
        let interrupted = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                BaselineWriteLock::acquire_unless(&baseline_path, &|| {
                    interrupted.load(std::sync::atomic::Ordering::SeqCst)
                })
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
            interrupted.store(true, std::sync::atomic::Ordering::SeqCst);
            let err = waiting
                .join()
                .unwrap()
                .err()
                .expect("no lock once interrupted");
            assert!(crate::interrupt::is_interrupted_err(&err), "{err:#}");
        });
        drop(other);
        // Free, but the signal has come: still no lock to write under.
        let err = BaselineWriteLock::acquire_unless(&baseline_path, &|| true)
            .err()
            .expect("no lock once interrupted");
        assert!(crate::interrupt::is_interrupted_err(&err), "{err:#}");
        assert!(BaselineWriteLock::acquire_unless(&baseline_path, &|| false).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A signal that comes after the lock was had, while the new text is made, still
    /// leaves the baseline as it was.
    #[test]
    fn a_writer_interrupted_after_it_has_the_lock_replaces_nothing() {
        let dir = fresh_dir("interrupted-late");
        let baseline_path = dir.join("baseline.json");
        write_scoped(&baseline_path, "pkg", "", &[], None, Some("pkg")).unwrap();
        let before = std::fs::read(&baseline_path).unwrap();
        let asked = std::sync::atomic::AtomicUsize::new(0);
        // Not yet when the lock is waited for, nor when it is had; then the signal.
        let err = write_scoped_unless(
            &baseline_path,
            "pkg",
            "",
            &[gap(3, "a < b", &["`a <= b`"])],
            None,
            WriteTarget {
                single_package: Some("pkg"),
                sole_member: false,
            },
            &|| asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 2,
        )
        .expect_err("nothing written once interrupted");
        assert!(crate::interrupt::is_interrupted_err(&err), "{err:#}");
        assert!(asked.load(std::sync::atomic::Ordering::SeqCst) >= 3);
        assert_eq!(std::fs::read(&baseline_path).unwrap(), before);
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("tmt-tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only a filesystem that cannot lock directories at all moves the lock beside the
    /// baseline; a lock that is refused (EACCES, EPERM under a security module) fails.
    #[cfg(unix)]
    #[test]
    fn only_a_filesystem_that_cannot_lock_directories_moves_the_lock_beside() {
        #[cfg(target_os = "linux")]
        let (eopnotsupp, enotsup, enolck) = (95, 95, 37);
        #[cfg(not(target_os = "linux"))]
        let (eopnotsupp, enotsup, enolck) = (102, 45, 77);
        for code in [eopnotsupp, enotsup, enolck, 22] {
            assert!(
                cannot_lock_directories(&std::io::Error::from_raw_os_error(code)),
                "{code}"
            );
        }
        for code in [1, 13, 5] {
            assert!(
                !cannot_lock_directories(&std::io::Error::from_raw_os_error(code)),
                "{code}"
            );
        }
    }

    /// Each writer reads the file, merges its package in and writes the whole file back:
    /// without mutual exclusion one writer's entries are lost to another's.
    #[test]
    fn concurrent_writers_of_one_baseline_keep_each_others_entries() {
        let dir = fresh_dir("concurrent");
        let baseline_path = dir.join("baseline.json");
        let packages: Vec<String> = (0..8).map(|n| format!("pkg{n}")).collect();
        std::thread::scope(|scope| {
            for package in &packages {
                let baseline_path = &baseline_path;
                scope.spawn(move || {
                    for round in 0..5 {
                        write_scoped(
                            baseline_path,
                            package,
                            "",
                            &[finding_with_id(&format!("{package}-{round}"))],
                            None,
                            None,
                        )
                        .unwrap();
                    }
                });
            }
        });
        let reloaded = load(&baseline_path).unwrap();
        for package in &packages {
            assert_eq!(
                reloaded.check_in_package(package, &finding_with_id(&format!("{package}-4"))),
                BaselineMatch::Suppressed,
                "the last entry of {package} was lost"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Findings at one place had one id and one entry. Now each has its own id, and what
    /// was accepted stays accepted, with its reason, and nothing else is.
    #[test]
    fn an_entry_for_all_findings_at_a_place_still_accepts_each_of_them() {
        let shared = "assertion_gap|src/lib.rs|f|a > b|0";
        let own = |variant: &str| crate::report::finding_variant_id(shared, &[variant]);
        let named = |id: &str, survivor: &str| {
            let mut finding = gap(10, "a > b", &[survivor]);
            finding.at_mut().id = id.to_string();
            finding.at_mut().item = "f".to_string();
            finding
        };
        let (first, second) = (named(shared, "`None`"), named(&own("0"), "`Some(0)`"));
        let new = named(&own("1"), "`Some(1)`");
        let entry = |package: &str, survivors: &[&str], reason: &str| BaselineEntry {
            id: shared.into(),
            package: package.into(),
            workspace_file: "src/lib.rs".into(),
            kind: "assertion_gap".into(),
            file: "src/lib.rs".into(),
            line: Some(10),
            item: "f".into(),
            code: "a > b".into(),
            survivors: survivors.iter().map(|s| s.to_string()).collect(),
            reason: reason.into(),
            variants: Variants::new(),
        };
        let dir = std::env::temp_dir().join(format!("tmt-baseline-divided-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("baseline.json");

        for package in ["pkg", ""] {
            let old = entry(package, &["`None`", "`Some(0)`"], "reviewed");
            std::fs::write(&path, render_entries(&[old], None)).unwrap();
            let baseline = load(&path).unwrap();
            assert!(baseline.knows_in_package("pkg", &first), "{package}");
            assert!(baseline.knows_in_package("pkg", &second), "{package}");
            assert_eq!(
                baseline.check_in_package("pkg", &new),
                BaselineMatch::NotFound
            );

            // Written again it has an entry for each, and only the first can be taken out.
            let target = WriteTarget {
                single_package: Some("pkg"),
                sole_member: true,
            };
            // The first was closed meanwhile: the entry is not gone, the second has it.
            for findings in [&[second.clone()][..], &[first.clone(), second.clone()]] {
                let old = entry(package, &["`None`", "`Some(0)`"], "reviewed");
                std::fs::write(&path, render_entries(&[old], None)).unwrap();
                let summary = write_scoped_for(&path, "pkg", "", findings, None, target).unwrap();
                assert_eq!((summary.written, summary.removed), (findings.len(), 0));
                let written = read_existing(&path).unwrap().unwrap().entries;
                assert!(
                    written.iter().all(|e| e.reason == "reviewed"),
                    "{written:?}"
                );
                assert!(
                    written.iter().all(|e| e.survivors.len() == 1),
                    "{written:?}"
                );
                let baseline = load(&path).unwrap();
                assert!(baseline.knows_in_package("pkg", &second));
                assert_eq!(
                    baseline.knows_in_package("pkg", &first),
                    findings.len() == 2
                );
                assert!(!baseline.knows_in_package("pkg", &new));
            }
        }

        // An entry of the package that knows the place decides, not one without a package.
        let entries = [
            entry("pkg", &["`None`"], ""),
            entry("", &["`None`", "`Some(0)`"], ""),
        ];
        let baseline = parse(&render_entries(&entries, None)).unwrap();
        assert!(!baseline.knows_in_package("pkg", &second));
        assert!(baseline.knows_in_package("other", &second));
        // An entry for one variant says nothing of the first.
        let mut only_second = entry("pkg", &["`Some(0)`"], "");
        only_second.id = second.at().id.clone();
        let baseline = parse(&render_entries(&[only_second], None)).unwrap();
        assert!(baseline.knows_in_package("pkg", &second));
        assert!(!baseline.knows_in_package("pkg", &first));
        // Ids alone (version 2) accepted whatever was at the place.
        let v2 = parse(&serde_json::json!({"version": 2, "findings": [shared]}).to_string());
        assert!(v2.unwrap().knows_in_package("pkg", &second));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every way in which entries under the shared id, under a finding's own id, with a
    /// package and without can meet: what they accept is told by a model that knows
    /// nothing of ids.
    #[test]
    fn entries_accept_a_finding_by_its_own_id_or_the_shared_one() {
        let shared = "assertion_gap|src/lib.rs|f|a > b|0";
        let names = ["`None`", "`Some(0)`", "`Some(1)`"];
        let id_of = |which: usize| match which {
            0 => shared.to_string(),
            _ => crate::report::finding_variant_id(shared, &[names[which]]),
        };
        let finding = |which: usize| {
            let mut finding = gap(10, "a > b", &[names[which]]);
            finding.at_mut().id = id_of(which);
            finding.at_mut().item = "f".to_string();
            finding
        };
        // An entry: the finding it is named for, and the survivors it lists (none of them
        // where only the id was written down, which accepts all under it).
        let accepted: [&[usize]; 5] = [&[], &[0], &[1], &[0, 1], &[0, 1, 2]];
        let mut kinds: Vec<Option<(usize, &[usize])>> = vec![None];
        for named in 0..names.len() {
            kinds.extend(accepted.iter().map(|listed| Some((named, *listed))));
        }
        let entry = |package: &str, (named, listed): (usize, &[usize])| {
            let survivors: Vec<&str> = listed.iter().map(|&which| names[which]).collect();
            let mut entry = serde_json::json!({"id": id_of(named), "survivors": survivors});
            if !package.is_empty() {
                entry["package"] = package.into();
            }
            entry
        };
        // Whether an entry is about the finding, and if so whether it accepts it.
        let says = |(named, listed): (usize, &[usize]), which: usize| {
            let about = named == which || named == 0;
            about.then_some(listed.is_empty() || listed.contains(&which))
        };
        let mut seen = 0;
        for own in &kinds {
            for other in &kinds {
                let entries: Vec<serde_json::Value> = own
                    .iter()
                    .map(|kind| entry("pkg", *kind))
                    .chain(other.iter().map(|kind| entry("", *kind)))
                    .collect();
                let file = serde_json::json!({"version": 3, "findings": entries});
                let baseline = parse(&file.to_string()).unwrap();
                for which in 0..names.len() {
                    let expected = own
                        .and_then(|kind| says(kind, which))
                        .or_else(|| other.and_then(|kind| says(kind, which)))
                        .unwrap_or(false);
                    assert_eq!(
                        baseline.knows_in_package("pkg", &finding(which)),
                        expected,
                        "{which}: {file:#}"
                    );
                    seen += 1;
                }
            }
        }
        assert_eq!(seen, 16 * 16 * 3);
    }

    /// Two long expressions can be cut to the same code with the same survivors. The entry
    /// of the first is not for the second, but one that was written for both is.
    #[test]
    fn an_entry_for_code_that_is_cut_does_not_accept_what_only_looks_the_same() {
        let shared = "assertion_gap|src/lib.rs|f|a_long_name(x)...|0";
        let named = |id: &str, site: &str| {
            let mut finding = gap(10, "a_long_name(x)...", &["`a_long_name(x)...`"]);
            finding.at_mut().id = id.to_string();
            finding.at_mut().item = "f".to_string();
            finding.at_mut().origin.site = site.to_string();
            finding
        };
        let later = |site: &str| {
            let id = crate::report::finding_variant_id(shared, &[site, ""]);
            named(&id, site)
        };
        let (first, second) = (named(shared, "first"), later("second"));
        // Another expression around the first has the plain id once it is written.
        let (around, first_inside) = (named(shared, "around"), later("first"));
        let dir = std::env::temp_dir().join(format!("tmt-baseline-cut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("baseline.json");
        let partial = PartialScope {
            scope: None,
            exclude_files: &[],
            exclude_base_dir: None,
            exclude_allowed_root: None,
            preserve_all_existing: true,
        };
        for package in ["", "pkg"] {
            let _ = std::fs::remove_file(&path);
            write_scoped(&path, package, "", std::slice::from_ref(&first), None, None).unwrap();
            let baseline = load(&path).unwrap();
            assert!(baseline.knows_in_package(package, &first));
            assert!(!baseline.knows_in_package(package, &second));
            assert!(!baseline.knows_in_package(package, &around));
            assert!(baseline.knows_in_package(package, &first_inside));
            // A part of the file is written again with the expression around the first: both
            // are known then, and another one around them is not.
            write_scoped(
                &path,
                package,
                "",
                std::slice::from_ref(&around),
                Some(&partial),
                None,
            )
            .unwrap();
            for again in [false, true] {
                let baseline = load(&path).unwrap();
                assert!(baseline.knows_in_package(package, &around), "{again}");
                assert!(baseline.knows_in_package(package, &first_inside), "{again}");
                assert!(!baseline.knows_in_package(package, &named(shared, "third")));
                write_scoped(
                    &path,
                    package,
                    "",
                    std::slice::from_ref(&around),
                    Some(&partial),
                    None,
                )
                .unwrap();
            }
            let _ = std::fs::remove_file(&path);
            write_scoped(&path, package, "", std::slice::from_ref(&first), None, None).unwrap();
            // The entries are as versions before this one read them.
            let mut file: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(
                file[FINDING_VARIANTS],
                serde_json::json!({package: {shared: {
                    first.at().variant().unwrap(): ["`a_long_name(x)...`"]
                }}})
            );
            file.as_object_mut().unwrap().remove(FINDING_VARIANTS);
            std::fs::write(&path, file.to_string()).unwrap();
            let baseline = load(&path).unwrap();
            assert!(baseline.knows_in_package(package, &second));

            // A partial run that finds the first leaves what was accepted for both.
            write_scoped(
                &path,
                package,
                "",
                std::slice::from_ref(&first),
                Some(&partial),
                None,
            )
            .unwrap();
            assert!(load(&path).unwrap().knows_in_package(package, &second));
            // One that finds both has an entry for each.
            write_scoped(
                &path,
                package,
                "",
                &[first.clone(), second.clone()],
                None,
                None,
            )
            .unwrap();
            let baseline = load(&path).unwrap();
            assert!(baseline.knows_in_package(package, &first));
            assert!(baseline.knows_in_package(package, &second));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An entry without a package is kept for the other members of a workspace, and its
    /// reason is that of the entries which take its place here.
    #[test]
    fn a_member_takes_over_the_reason_of_a_shared_entry_without_a_package() {
        let shared = "assertion_gap|src/lib.rs|f|a > b|0";
        let mut second = gap(10, "a > b", &["`Some(0)`"]);
        second.at_mut().id = crate::report::finding_variant_id(shared, &["second"]);
        second.at_mut().item = "f".to_string();
        let dir = std::env::temp_dir().join(format!("tmt-baseline-reason-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("baseline.json");
        let old = serde_json::json!({"version": 3, "findings": [
            {"id": shared, "survivors": ["`None`", "`Some(0)`"], "reason": "reviewed"},
        ]});
        std::fs::write(&path, old.to_string()).unwrap();
        write_scoped(&path, "pkg", "", std::slice::from_ref(&second), None, None).unwrap();
        let entries = read_existing(&path).unwrap().unwrap().entries;
        let told: Vec<(&str, &str)> = (entries.iter())
            .map(|entry| (entry.package.as_str(), entry.reason.as_str()))
            .collect();
        assert_eq!(told, [("", "reviewed"), ("pkg", "reviewed")]);

        // Where the package has an entry of its own, that decides, and its reason counts.
        let old = serde_json::json!({"version": 3, "findings": [
            {"id": shared, "survivors": ["`None`", "`Some(0)`"], "reason": "of another"},
            {"id": shared, "package": "pkg", "survivors": ["`Some(0)`"], "reason": "own"},
        ]});
        std::fs::write(&path, old.to_string()).unwrap();
        write_scoped(&path, "pkg", "", &[second], None, None).unwrap();
        let entries = read_existing(&path).unwrap().unwrap().entries;
        let told: Vec<(&str, &str)> = (entries.iter())
            .map(|entry| (entry.package.as_str(), entry.reason.as_str()))
            .collect();
        assert_eq!(told, [("", "of another"), ("pkg", "own")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every order in which partial runs can write two findings that are cut alike, each
    /// under the plain id or its own as the code around them changes: what is accepted
    /// afterwards is what was written for that finding, and nothing else.
    #[test]
    fn what_is_written_for_code_that_is_cut_is_accepted_of_that_code_alone() {
        let shared = "assertion_gap|src/lib.rs|f|a_long_name(x)...|0";
        let finding = |(site, plain): (&str, bool), survivors: &[&str]| {
            let mut finding = gap(10, "a_long_name(x)...", survivors);
            let at = finding.at_mut();
            at.item = "f".to_string();
            at.origin.site = site.to_string();
            at.id = match plain {
                true => shared.to_string(),
                false => crate::report::finding_variant_id(shared, &[site, ""]),
            };
            finding
        };
        let names = [("a", true), ("a", false), ("b", true), ("b", false)];
        let survivors: [&'static [&'static str]; 3] = [&["`x`"], &["`y`"], &["`x`", "`y`"]];
        let steps: Vec<_> = (names.iter())
            .flat_map(|name| survivors.iter().map(move |texts| (*name, *texts)))
            .collect();
        let partial = PartialScope {
            scope: None,
            exclude_files: &[],
            exclude_base_dir: None,
            exclude_allowed_root: None,
            preserve_all_existing: true,
        };
        let dir = std::env::temp_dir().join(format!("tmt-baseline-orders-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let accepts_what_was_written = |path: &Path, written: &[(&str, &str)]| -> usize {
            let baseline = load(path).unwrap();
            let mut seen = 0;
            for (site, plain) in names.iter().chain(&[("c", true), ("c", false)]) {
                for text in ["`x`", "`y`"] {
                    assert_eq!(
                        baseline.knows_in_package("pkg", &finding((site, *plain), &[text])),
                        written.contains(&(*site, text)),
                        "{site} {plain} {text} after {written:?}: {}",
                        std::fs::read_to_string(path).unwrap()
                    );
                    seen += 1;
                }
            }
            seen
        };
        // The file after one step is where each of the next starts from.
        let after = |path: &Path, from: Option<&Path>, step: &((&'static str, bool), &[&str])| {
            let _ = std::fs::remove_file(path);
            if let Some(from) = from {
                std::fs::copy(from, path).unwrap();
            }
            let found = [finding(step.0, step.1)];
            write_scoped(path, "pkg", "", &found, Some(&partial), None).unwrap();
        };
        let seen: usize = std::thread::scope(|scope| {
            // The two findings are alike, and so are the two survivors: a first step with the
            // others is one of these with the names exchanged.
            let first_steps =
                (steps.iter()).filter(|(name, texts)| name.0 == "a" && texts[0] == "`x`");
            let runs: Vec<_> = (first_steps.enumerate())
                .map(|(index, first)| {
                    let [one, two, three] =
                        [1, 2, 3].map(|step| dir.join(format!("{index}-{step}.json")));
                    let (steps, after, check) = (&steps, &after, &accepts_what_was_written);
                    scope.spawn(move || {
                        let of = |step: &((&'static str, bool), &'static [&'static str])| {
                            (step.1.iter().map(|text| (step.0.0, *text))).collect::<Vec<_>>()
                        };
                        after(&one, None, first);
                        let mut seen = check(&one, &of(first));
                        for second in steps {
                            after(&two, Some(&one), second);
                            let written = [of(first), of(second)].concat();
                            seen += check(&two, &written);
                            for third in steps {
                                after(&three, Some(&two), third);
                                seen += check(&three, &[written.clone(), of(third)].concat());
                            }
                        }
                        seen
                    })
                })
                .collect();
            runs.into_iter().map(|run| run.join().unwrap()).sum()
        });
        assert_eq!(seen, 4 * (1 + 12 + 12 * 12) * 12);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
