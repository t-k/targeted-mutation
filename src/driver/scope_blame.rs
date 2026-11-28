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

fn has_parent_or_root_component(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    })
}

/// Resolves a single `--lines` selector against one package, accepting either a
/// package-relative path (`src/lib.rs:6`) or a workspace-relative path pointing into
/// that package (`crates/pricing/src/lib.rs:6`).
///
/// Returns `Ok(Some((workspace_relative_path, range)))` when matched and in-bounds,
/// `Ok(None)` when the selector does not match a file in this package, or `Err` when
/// syntax is invalid or the requested line range starts past the end of the file.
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
    let prefix = package_dir
        .strip_prefix(workspace_root)
        .unwrap_or(Path::new(""));

    // 1. Package-relative path (may traverse `..` into a sibling shared module
    //    like `../shared.rs`, as long as it stays inside `workspace_root`).
    let ws_rel_from_pkg = normalize(&prefix.join(raw_path));
    let candidate_pkg = if !has_parent_or_root_component(&ws_rel_from_pkg) {
        let full = workspace_root.join(&ws_rel_from_pkg);
        full.is_file().then_some((ws_rel_from_pkg, full))
    } else {
        None
    };

    // 2. Workspace-relative path pointing inside this package.
    let candidate = candidate_pkg.or_else(|| {
        if prefix.as_os_str().is_empty() {
            return None;
        }
        let ws_rel = normalize(raw_path);
        if has_parent_or_root_component(&ws_rel) || !ws_rel.starts_with(prefix) {
            return None;
        }
        let full = workspace_root.join(&ws_rel);
        full.is_file().then_some((ws_rel, full))
    });

    let Some((ws_rel, full)) = candidate else {
        return Ok(None);
    };

    if range != (1, usize::MAX) {
        let text = std::fs::read_to_string(&full)
            .with_context(|| format!("reading `{}` for `--lines {spec}`", full.display()))?;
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
    package_dir: &Path,
    copy: &Path,
    package_name: &str,
    allow_unmatched_lines: bool,
) -> Result<Option<Scope>> {
    if options.since.is_none() && options.lines.is_empty() {
        return Ok(None);
    }
    let mut scope = Scope::default();
    for spec in &options.lines {
        match resolve_line_spec_in_package(spec, copy, package_dir)? {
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

/// What changed in the workspace since a revision, as `git diff -U0` says it.
pub(super) fn since_diff(workspace: &Path, revision: &str) -> Result<String> {
    // `--relative` gives paths from the workspace root even inside a larger repository.
    git_output(
        workspace,
        &[
            "diff",
            "-U0",
            "--inter-hunk-context=0",
            "--no-color",
            "--no-ext-diff",
            "--relative",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            revision,
            "--",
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
