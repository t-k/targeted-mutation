//! Diff scope resolution, compile-error site blaming, domain inference, and audit verdicts.

use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::instrument::{self, LiteralSide};
use crate::scope::Scope;

use super::*;

/// Whether re-running a surviving mutant against all tests proved the selective run missed a kill.
/// An unevaluated run or an unconfirmed parallel timeout is not evidence of disagreement.
pub(super) fn audit_all_tests_disagrees(again: &JobResult) -> bool {
    again.survived.is_none() && !again.unable && !again.unconfirmed_timeout
}

/// Compares a probe job verdict with its source-built twin.
/// Returns `None` when either side cannot be judged, or `Some(disagrees)`.
pub(super) fn audit_source_comparison(probe: &JobResult, built: Option<Outcome>) -> Option<bool> {
    if probe.unable || probe.unconfirmed_timeout {
        return None;
    }
    let built = built.filter(|outcome| *outcome != Outcome::Unable)?;
    let as_probe = probe.survived.is_some();
    Some((built == Outcome::Pass) != as_probe)
}

/// Normalizes `base.join(rel)` without allowing `..` to ascend past the root.
/// Returns `None` if `rel` is absolute or traverses above the root.
fn normalize_within_root(base: &Path, rel: &Path) -> Option<PathBuf> {
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for component in base.components().chain(rel.components()) {
        match component {
            std::path::Component::Normal(name) => parts.push(name.to_os_string()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return None,
        }
    }
    let mut out = PathBuf::new();
    for part in parts {
        out.push(part);
    }
    Some(out)
}

/// Checks that `full` exists as a regular file whose canonical target remains inside `workspace_canon`.
fn confined_regular_file(full: &Path, workspace_canon: &Path) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(full).ok()?;
    if meta.is_dir() {
        return None;
    }
    let canon = full.canonicalize().ok()?;
    if !canon.starts_with(workspace_canon) {
        return None;
    }
    canon.is_file().then_some(canon)
}

/// Resolves a single `--lines` selector against one package, accepting either a
/// package-relative path (`src/lib.rs:6` or `../shared.rs:1`) or a workspace-relative
/// path pointing into that package (`crates/pricing/src/lib.rs:6`).
///
/// Rejects path traversal above `workspace_root` and symlinks resolving outside `workspace_root`.
pub(super) fn resolve_line_spec_in_package(
    spec: &str,
    workspace_root: &Path,
    package_dir: &Path,
) -> Result<Option<(String, (usize, usize))>> {
    let (raw_file, range) = crate::scope::parse_line_spec(spec)?;
    let raw_path = Path::new(&raw_file);
    if raw_path.is_absolute() {
        return Ok(None);
    }
    let workspace_canon = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    let prefix = package_dir
        .strip_prefix(workspace_root)
        .unwrap_or(Path::new(""));

    // 1. Package-relative path (may traverse `..` into a sibling shared module
    //    like `../shared.rs`, as long as it stays inside `workspace_root`).
    let candidate_pkg = normalize_within_root(prefix, raw_path).and_then(|ws_rel| {
        let full = workspace_root.join(&ws_rel);
        confined_regular_file(&full, &workspace_canon).map(|canon| (ws_rel, canon))
    });

    // 2. Workspace-relative path pointing inside this package.
    let candidate = candidate_pkg.or_else(|| {
        if prefix.as_os_str().is_empty() {
            return None;
        }
        let ws_rel = normalize_within_root(Path::new(""), raw_path)?;
        if !ws_rel.starts_with(prefix) {
            return None;
        }
        let full = workspace_root.join(&ws_rel);
        confined_regular_file(&full, &workspace_canon).map(|canon| (ws_rel, canon))
    });

    let Some((ws_rel, canon)) = candidate else {
        return Ok(None);
    };

    if range != (1, usize::MAX) {
        let text = std::fs::read_to_string(&canon)
            .with_context(|| format!("reading `{}` for `--lines {spec}`", canon.display()))?;
        let total_lines = crate::scope::line_count(&text);
        if range.0 > total_lines {
            let display = ws_rel.to_string_lossy().replace('\\', "/");
            bail!(
                "`--lines {spec}` is out of range for `{display}` (file has {total_lines} {})",
                if total_lines == 1 { "line" } else { "lines" }
            );
        }
    }

    Ok(Some((ws_rel.to_string_lossy().replace('\\', "/"), range)))
}

/// Validates `--lines` selectors across all selected workspace packages before building.
pub(super) fn validate_workspace_lines(
    specs: &[String],
    workspace_root: &Path,
    packages: &[&Package],
) -> Result<()> {
    let workspace_canon = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    for spec in specs {
        let mut matched_any = false;
        for pkg in packages {
            let pkg_dir = pkg.manifest_path.parent().unwrap_or(workspace_root);
            let pkg_dir_canon = pkg_dir
                .canonicalize()
                .unwrap_or_else(|_| pkg_dir.to_path_buf());
            if resolve_line_spec_in_package(spec, &workspace_canon, &pkg_dir_canon)?.is_some() {
                matched_any = true;
            }
        }
        if !matched_any {
            bail!("`--lines {spec}` did not match any file in the selected workspace packages");
        }
    }
    Ok(())
}

/// The lines to analyse, from `--since` and `--lines`; `None` for everything. File names
/// are relative to the workspace root.
pub(super) fn requested_scope(
    options: &Options,
    workspace: &Path,
    package_orig_dir: &Path,
    package_name: &str,
    allow_unmatched_lines: bool,
) -> Result<Option<Scope>> {
    if options.since.is_none() && options.lines.is_empty() {
        return Ok(None);
    }
    let workspace_canon = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let package_canon = package_orig_dir
        .canonicalize()
        .unwrap_or_else(|_| package_orig_dir.to_path_buf());
    let mut scope = Scope::default();
    for spec in &options.lines {
        match resolve_line_spec_in_package(spec, &workspace_canon, &package_canon)? {
            Some((ws_rel, range)) => scope.add(&ws_rel, range),
            None if allow_unmatched_lines => {}
            None => {
                bail!("`--lines {spec}` did not match any file in package `{package_name}`");
            }
        }
    }
    if let Some(revision) = &options.since {
        scope.merge(Scope::from_diff(&since_diff(workspace, revision)?));
        // `-z`: the names as they are, not quoted.
        for file in git_output(
            workspace,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )?
        .split('\0')
        .filter(|file| !file.is_empty())
        {
            scope.add_whole_file(file);
        }
    }
    Ok(Some(scope))
}

pub(super) fn git_output(workspace: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .output()
        .context("running git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Files modified, added, deleted, renamed, or untracked in the workspace since `revision`.
pub(super) fn since_changed_files(workspace: &Path, revision: &str) -> Result<Vec<String>> {
    let mut files = std::collections::BTreeSet::new();
    // `--name-status -z` reports both old and new paths for renames as well as deleted files.
    let diff_out = git_output(
        workspace,
        &["diff", "--name-status", "--relative", "-z", revision, "--"],
    )?;
    let mut iter = diff_out.split('\0').filter(|s| !s.is_empty());
    while let Some(status) = iter.next() {
        if status.starts_with('R') || status.starts_with('C') {
            if let Some(old_path) = iter.next() {
                files.insert(old_path.replace('\\', "/"));
            }
            if let Some(new_path) = iter.next() {
                files.insert(new_path.replace('\\', "/"));
            }
        } else if let Some(path) = iter.next() {
            files.insert(path.replace('\\', "/"));
        }
    }
    let untracked = git_output(
        workspace,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?;
    for file in untracked.split('\0').filter(|s| !s.is_empty()) {
        files.insert(file.replace('\\', "/"));
    }
    Ok(files.into_iter().collect())
}

/// Returns `(git_top, status_by_git_rel, untracked_git_rels)` from `git diff --no-renames`
/// and `git ls-files --others --exclude-standard` inspected from the Git top-level.
pub(super) fn rev_diff_statuses(
    workspace: &Path,
    revision: &str,
) -> Result<(
    PathBuf,
    std::collections::BTreeMap<String, char>,
    std::collections::BTreeSet<String>,
)> {
    let top_raw = git_output(workspace, &["rev-parse", "--show-toplevel"])?;
    let git_top = PathBuf::from(top_raw.trim_end_matches(['\r', '\n']));
    let git_top = git_top.canonicalize().unwrap_or(git_top);
    let diff_out = git_output(
        &git_top,
        &[
            "diff",
            "--no-renames",
            "--name-status",
            "-z",
            "--end-of-options",
            revision,
            "--",
        ],
    )?;
    let mut statuses = std::collections::BTreeMap::new();
    let mut iter = diff_out.split('\0').filter(|s| !s.is_empty());
    while let Some(status) = iter.next() {
        let code = status.chars().next().unwrap_or('M');
        if matches!(code, 'R' | 'C') {
            if let Some(old_path) = iter.next() {
                statuses.insert(old_path.replace('\\', "/"), 'D');
            }
            if let Some(new_path) = iter.next() {
                statuses.insert(new_path.replace('\\', "/"), 'A');
            }
        } else if let Some(path) = iter.next() {
            statuses.insert(path.replace('\\', "/"), code);
        }
    }
    let untracked_out = git_output(
        &git_top,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )?;
    let untracked = untracked_out
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(|s| s.replace('\\', "/"))
        .collect();
    Ok((git_top, statuses, untracked))
}

/// Reads the UTF-8 content of `git_rel` (relative to `git_top`) at `revision`, returning `Ok(None)`
/// if the blob did not exist or was not UTF-8 text.
pub(super) fn git_show_at_rev(
    git_top: &Path,
    revision: &str,
    git_rel: &str,
) -> Result<Option<String>> {
    let spec = format!("{revision}:{git_rel}");
    let out = Command::new("git")
        .arg("-C")
        .arg(git_top)
        .args(["cat-file", "-p", &spec])
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("reading {spec} from git"))?;
    if !out.status.success() {
        return Ok(None);
    }
    Ok(String::from_utf8(out.stdout).ok())
}

/// Whether any production input, build/manifest/data file, external workspace file, or
/// non-test deleted/renamed file changed since `revision` (inspected from the Git top-level with
/// `--no-renames` plus untracked files).
///
/// Returns `false` only when every changed, deleted, or untracked path in the repository
/// (outside `ignore_dirs`) is a `.rs` file inside `workspace` that is proven test-only:
/// - untracked / newly added (`A`): in `curr_test_only_copy_files`,
/// - deleted (`D`): in `rev_test_only_copy_files`,
/// - modified (`M`): either in both `curr_test_only_copy_files` and `rev_test_only_copy_files`,
///   or in `pure_test_only_copy_files` (inline `#[cfg(test)]`/`#[test]` or whitespace/comment changes only).
#[allow(clippy::too_many_arguments)]
pub(super) fn has_non_test_changes_since(
    workspace: &Path,
    copy: &Path,
    ignore_dirs: &[&Path],
    git_top: &Path,
    diff_statuses: &std::collections::BTreeMap<String, char>,
    pure_test_only_copy_files: &HashSet<PathBuf>,
    curr_test_only_copy_files: &HashSet<PathBuf>,
    rev_test_only_copy_files: &HashSet<PathBuf>,
) -> Result<bool> {
    let is_ignored_dir = |full: &Path| ignore_dirs.iter().any(|dir| full.starts_with(dir));

    let untracked_out = git_output(
        git_top,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )?;
    for raw in untracked_out.split('\0').filter(|s| !s.is_empty()) {
        let rel = raw.replace('\\', "/");
        let full = git_top.join(&rel);
        if is_ignored_dir(&full) {
            continue;
        }
        let Ok(ws_rel) = full.strip_prefix(workspace) else {
            return Ok(true);
        };
        if !rel.ends_with(".rs") || !full.is_file() {
            return Ok(true);
        }
        let copy_path = normalize(&copy.join(ws_rel));
        if !curr_test_only_copy_files.contains(&copy_path) {
            return Ok(true);
        }
    }

    for (rel, &status) in diff_statuses {
        let full = git_top.join(rel);
        if is_ignored_dir(&full) {
            continue;
        }
        let Ok(ws_rel) = full.strip_prefix(workspace) else {
            return Ok(true);
        };
        if !rel.ends_with(".rs") {
            return Ok(true);
        }
        let copy_path = normalize(&copy.join(ws_rel));
        match status {
            'D' => {
                if !rev_test_only_copy_files.contains(&copy_path) {
                    return Ok(true);
                }
            }
            'A' => {
                if !full.is_file() || !curr_test_only_copy_files.contains(&copy_path) {
                    return Ok(true);
                }
            }
            'M' => {
                if !full.is_file() {
                    return Ok(true);
                }
                let both_test_only = curr_test_only_copy_files.contains(&copy_path)
                    && rev_test_only_copy_files.contains(&copy_path);
                if !both_test_only && !pure_test_only_copy_files.contains(&copy_path) {
                    return Ok(true);
                }
            }
            _ => return Ok(true),
        }
    }

    Ok(false)
}

/// What changed in the workspace since a revision, as `git diff -U0` says it.
pub(super) fn since_diff(workspace: &Path, revision: &str) -> Result<String> {
    // `--relative` gives paths from the workspace root even inside a larger repository.
    // `--text` and `--no-textconv` scoped to `*.rs` ensure `.gitattributes` `-diff` or
    // custom diff drivers cannot hide changed Rust source lines without expanding large
    // non-Rust binary assets into memory.
    git_output(
        workspace,
        &[
            "diff",
            "-U0",
            "--inter-hunk-context=0",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--text",
            "--relative",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            revision,
            "--",
            "*.rs",
        ],
    )
}

/// Whether a compiler error is caused by a missing external file or compile-time
/// environment variable that probe instrumentation cannot introduce or fix.
/// Errors whose primary span lies inside probe-inserted text (for example an
/// `--error 'env!("...")'` expression) are treated as probe errors so repair can disable them.
pub(super) fn is_non_probe_error(error: &CompileError, files: &[SourceFile], copy: &Path) -> bool {
    let in_inserted_probe = error.primary.iter().any(|span| {
        let path = copy.join(&span.file);
        files
            .iter()
            .find(|f| f.path == path)
            .and_then(|f| f.rendered.as_ref())
            .is_some_and(|rendered| rendered.inserted_by(span.byte_start).is_some())
    });
    if in_inserted_probe {
        return false;
    }
    let msg = error.message.as_str();
    let rendered = error.rendered.as_str();
    msg.starts_with("couldn't read ")
        || rendered.contains("error: couldn't read ")
        || (msg.starts_with("environment variable ")
            && msg.ends_with(" not defined at compile time"))
        || (rendered.contains("environment variable ")
            && rendered.contains(" not defined at compile time"))
        || error.code.as_deref() == Some("E0583")
        || msg.starts_with("file not found for module ")
}

/// The sites to disable for one compile error, from the most to the least specific guess:
/// the innermost site at a primary span, at a secondary span, any site on the line of a
/// primary span, and finally every site of the file.
pub(super) fn blame_error(
    error: &CompileError,
    files: &[SourceFile],
    copy: &Path,
    disabled: &HashSet<u32>,
) -> Vec<u32> {
    if is_non_probe_error(error, files, copy) {
        return vec![];
    }
    let enabled = |id: u32| !disabled.contains(&id);
    let file_of = |span: &ErrorSpan| {
        let path = copy.join(&span.file);
        files.iter().find(|f| f.path == path)
    };
    let innermost = |spans: &[ErrorSpan]| -> Vec<u32> {
        let mut ids = vec![];
        for span in spans {
            if let Some(file) = file_of(span) {
                let rendered = file.rendered.as_ref().expect("rendered before building");
                // Inside the text of a probe, that probe is the one that does not fit.
                match rendered
                    .inserted_by(span.byte_start)
                    .filter(|id| enabled(*id))
                {
                    Some(id) => ids.push(id),
                    None => ids.extend(instrument::blame(
                        &file.sites,
                        &enabled,
                        rendered.to_original(span.byte_start),
                    )),
                }
            }
        }
        ids
    };
    let widen = |lines: usize| -> Vec<u32> {
        let mut ids = vec![];
        for span in &error.primary {
            if let Some(file) = file_of(span) {
                ids.extend(
                    file.sites
                        .iter()
                        .filter(|s| enabled(s.id) && s.line.abs_diff(span.line) <= lines)
                        .map(|s| s.id),
                );
            }
        }
        ids
    };
    [&error.primary, &error.secondary]
        .into_iter()
        .map(|spans| innermost(spans))
        .chain([0, NEARBY_LINES, usize::MAX].into_iter().map(widen))
        .find(|ids| !ids.is_empty())
        .unwrap_or_default()
}

/// Range of `D = lhs - rhs` that the operand types allow, when one side is a literal.
pub(super) fn domain_of(
    literal: LiteralSide,
    bounds: Option<&crate::trace::TypeBounds>,
) -> Option<(i128, i128)> {
    let bounds = bounds?;
    // A literal past the values of the type it is compared with is another number
    // there (`256i8` is 0 where that is allowed): nothing is known of the difference.
    let within = |k: i128, (low, high): (i128, i128)| (low <= k && k <= high).then_some(k);
    match literal {
        LiteralSide::Rhs(k) => {
            let k = within(k, bounds.lhs)?;
            Some((bounds.lhs.0.checked_sub(k)?, bounds.lhs.1.checked_sub(k)?))
        }
        LiteralSide::Lhs(k) => {
            let k = within(k, bounds.rhs)?;
            Some((k.checked_sub(bounds.rhs.1)?, k.checked_sub(bounds.rhs.0)?))
        }
        LiteralSide::None => None,
    }
}
