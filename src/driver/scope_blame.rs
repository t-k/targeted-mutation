//! Diff scope resolution, compile-error site blaming, domain inference, and audit verdicts.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashSet;
use std::path::Path;

use crate::baseline::normalize_within_root;
use crate::instrument::{self, LiteralSide};
use crate::scope::{Scope, Separators};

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
    let built =
        built.filter(|outcome| !matches!(outcome, Outcome::Unable | Outcome::ExternalKill))?;
    let as_probe = probe.survived.is_some();
    Some((built == Outcome::Pass) != as_probe)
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
            let display = ws_rel.to_string_lossy().with_separators();
            bail!(
                "`--lines {spec}` is out of range for `{display}` (file has {total_lines} {})",
                if total_lines == 1 { "line" } else { "lines" }
            );
        }
    }

    Ok(Some((ws_rel.to_string_lossy().with_separators(), range)))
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

/// The lines to analyse that `--lines` asks for; `None` for everything. File names are
/// relative to the workspace root. The lines of `--since` are added once the copy is
/// made (`SinceChanges::scope`).
pub(super) fn requested_scope(
    options: &Options,
    workspace: &Path,
    package_orig_dir: &Path,
    package_name: &str,
    allow_unmatched_lines: bool,
) -> Result<Option<Scope>> {
    if options.lines.is_empty() {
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
    Ok(Some(scope))
}

/// What git says about the repository `dir` is in (`git_index::user_repository`).
pub(super) fn git_output(dir: &Path, args: &[&str]) -> Result<String> {
    let output = git_index::user_repository(dir)
        .args(args)
        .stdin(Stdio::null())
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

/// The name of one object, as `git rev-parse` prints it: nothing else on the line (a
/// range prints two lines, `^A` a name with a `^` before it).
fn object_id(printed: &str) -> Option<&str> {
    let id = printed.strip_suffix('\n').unwrap_or(printed);
    let id = id.strip_suffix('\r').unwrap_or(id);
    (matches!(id.len(), 40 | 64) && id.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(id)
}

/// Where the changes since `--since REV` start: the merge base of the commit that REV
/// names right now and `HEAD`, so that what others did on REV's branch meanwhile is no
/// change of this one. A tree has no history and is compared as it is (it is a state of
/// the files too, and `git write-tree` gives one without a commit).
///
/// Without a merge base (a shallow clone, unrelated histories) there is nothing to
/// compare with: neither all code nor none is the code that changed.
///
/// REV is never an option to git (`--end-of-options`), and is one revision: a range
/// (`A..B`, `A...`), an exclusion (`^A`) and a blob mean something else to `git diff`
/// than "the code as it was", and are refused.
pub(super) fn resolve_since(workspace: &Path, revision: &str) -> Result<String> {
    let verify = |name: &str| -> std::result::Result<String, String> {
        let output = git_index::user_repository(workspace)
            .args(["rev-parse", "--verify", "--end-of-options", name])
            .stdin(Stdio::null())
            .output()
            .map_err(|err| format!("running git: {err}"))?;
        let printed = String::from_utf8_lossy(&output.stdout);
        match object_id(&printed) {
            Some(id) if output.status.success() => Ok(id.to_string()),
            _ => Err(String::from_utf8_lossy(&output.stderr)
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("it is not one revision")
                .trim()
                .to_string()),
        }
    };
    let refused = |why: String| {
        anyhow!(
            "`--since {}` does not name one commit: {}. Pass a single revision, such as \
             `--since origin/main`",
            report::sanitize_inline(revision),
            report::sanitize_inline(&why)
        )
    };
    if revision.is_empty() || revision.contains(['\0', '\n', '\r']) {
        return Err(refused("it is not a revision".to_string()));
    }
    if revision.starts_with('-') {
        return Err(refused(
            "a revision does not start with `-`, and an option is not passed on to git".to_string(),
        ));
    }
    let named = verify(revision).map_err(refused)?;
    let Ok(commit) = verify(&format!("{named}^{{commit}}")) else {
        return verify(&format!("{named}^{{tree}}"))
            .map_err(|_| refused("it names neither a commit nor a tree".to_string()));
    };
    let head = verify("HEAD^{commit}").map_err(|why| {
        anyhow!(
            "`--since {}`: HEAD names no commit to compare with: {}",
            report::sanitize_inline(revision),
            report::sanitize_inline(&why)
        )
    })?;
    let output = git_index::user_repository(workspace)
        .args(["merge-base", &commit, &head])
        .stdin(Stdio::null())
        .output()
        .context("running git")?;
    let printed = String::from_utf8_lossy(&output.stdout);
    match object_id(&printed) {
        Some(base) if output.status.success() => Ok(base.to_string()),
        _ => {
            let why = String::from_utf8_lossy(&output.stderr);
            let why = why.lines().find(|line| !line.trim().is_empty());
            Err(anyhow!(
                "`--since {}` and HEAD have no merge base{}. In a shallow clone, fetch the \
                 history first (`git fetch --unshallow`, or `fetch-depth: 0` in \
                 actions/checkout)",
                report::sanitize_inline(revision),
                why.map_or_else(String::new, |why| format!(
                    " ({})",
                    report::sanitize_inline(why.trim())
                ))
            ))
        }
    }
}

/// `resolve_since`, once for the whole process: every package of a workspace run, and
/// every later question of one run, is about the object REV named the first time. A
/// branch that moves while the run goes on does not move the comparison.
pub(super) fn pinned_since(workspace: &Path, revision: &str) -> Result<String> {
    use std::sync::{Mutex, OnceLock};
    static PINNED: OnceLock<Mutex<BTreeMap<(PathBuf, String), String>>> = OnceLock::new();
    let key = (workspace.to_path_buf(), revision.to_string());
    let pinned = PINNED.get_or_init(Default::default);
    if let Some(found) = pinned.lock().expect("no panic while held").get(&key) {
        return Ok(found.clone());
    }
    let resolved = resolve_since(workspace, revision)?;
    Ok(pinned
        .lock()
        .expect("no panic while held")
        .entry(key)
        .or_insert(resolved)
        .clone())
}

/// `<mode> <type> <object>` of `path` in the tree `base` of the repository at `top`;
/// `None` when the tree has no such path.
fn tree_entry(top: &Path, base: &str, path: &str) -> Result<Option<(String, String)>> {
    // A path is a path here, whatever characters it has.
    let output = git_index::user_repository(top)
        .args(["--literal-pathspecs", "ls-tree", "-z", "--full-tree", base])
        .arg("--")
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .context("running git")?;
    if !output.status.success() {
        bail!(
            "git could not read `{path}` at {}: {}",
            report::short_revision(base),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let listed = String::from_utf8_lossy(&output.stdout);
    for entry in listed.split('\0').filter(|entry| !entry.is_empty()) {
        let Some((meta, name)) = entry.split_once('\t') else {
            bail!("git ls-tree printed an entry that cannot be read: {entry}");
        };
        let mut meta = meta.split(' ');
        if let (Some(_mode), Some(kind), Some(object)) = (meta.next(), meta.next(), meta.next())
            && name == path
        {
            return Ok(Some((kind.to_string(), object.to_string())));
        }
    }
    Ok(None)
}

/// The UTF-8 text of `path` in the tree `base`: `Ok(None)` when the tree has no file
/// there, or the file is not UTF-8 text. Any other failure is an error: "git could not
/// tell" is not "it was not there".
fn text_at(top: &Path, base: &str, path: &str) -> Result<Option<String>> {
    let Some((kind, object)) = tree_entry(top, base, path)? else {
        return Ok(None);
    };
    if kind != "blob" {
        return Ok(None);
    }
    let output = git_index::user_repository(top)
        .args(["cat-file", "blob", &object])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("reading `{path}` at {base} from git"))?;
    if !output.status.success() {
        bail!(
            "git could not read `{path}` at {}: {}",
            report::short_revision(base),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8(output.stdout).ok())
}

/// What a path of a tree is.
#[derive(Debug, PartialEq, Eq)]
enum TextAt {
    /// The tree has no file there.
    Absent,
    /// A file that is not UTF-8 text.
    NotText,
    Text(String),
}

/// What the copy has of a file.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Copied {
    Missing,
    /// A file that is not UTF-8 text.
    NotText,
    Text(String),
}

/// The paths (from the repository at `top`) that git ignores there.
fn ignored_by<'a>(top: &Path, paths: impl Iterator<Item = &'a str>) -> Result<BTreeSet<String>> {
    use std::io::Write;
    let input: Vec<u8> = paths.flat_map(|path| path.bytes().chain([0])).collect();
    if input.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut child = git_index::user_repository(top)
        .args(["check-ignore", "-z", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git check-ignore")?;
    let mut stdin = child.stdin.take().expect("piped");
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child
        .wait_with_output()
        .context("running git check-ignore")?;
    let written = writer.join();
    // 0: some are ignored; 1: none is.
    if !matches!(output.status.code(), Some(0 | 1)) || !matches!(written, Ok(Ok(()))) {
        bail!(
            "git check-ignore failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
}

/// `text_at` for many paths of the tree `base`, read by one `git cat-file --batch`.
fn texts_at(top: &Path, base: &str, paths: &[&str]) -> Result<Vec<TextAt>> {
    use std::io::{BufRead, Read, Write};
    // A request is one line: a name with a line end in it is asked on its own.
    if paths.iter().any(|path| path.contains(['\n', '\r'])) {
        return paths
            .iter()
            .map(|path| {
                Ok(match text_at(top, base, path)? {
                    Some(text) => TextAt::Text(text),
                    None => TextAt::Absent,
                })
            })
            .collect();
    }
    let mut child = git_index::user_repository(top)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git cat-file")?;
    let mut input = child.stdin.take().expect("piped");
    let requests: String = paths
        .iter()
        .map(|path| format!("{base}:{path}\n"))
        .collect();
    // Written while the answers are read: neither side waits on a full pipe.
    let writer = std::thread::spawn(move || input.write_all(requests.as_bytes()));
    // And what git says on its error output: unread, a full pipe would stop it.
    let mut errors = child.stderr.take().expect("piped");
    let said = std::thread::spawn(move || {
        let mut stderr = Vec::new();
        let _ = errors.read_to_end(&mut stderr);
        stderr
    });
    let mut output = std::io::BufReader::new(child.stdout.take().expect("piped"));
    let mut found = Vec::with_capacity(paths.len());
    let read = (|| -> Result<()> {
        for path in paths {
            let mut header = String::new();
            if output.read_line(&mut header)? == 0 {
                bail!("git cat-file ended before `{path}` was read");
            }
            // `<object> <type> <size>` for an object, `<request> missing` (or
            // `ambiguous`) for none.
            let fields: Vec<&str> = header.trim_end_matches('\n').rsplitn(3, ' ').collect();
            let object = match fields.as_slice() {
                [size, kind, id] if object_id(id).is_some() => {
                    size.parse::<usize>().ok().map(|size| (*kind, size))
                }
                _ => None,
            };
            let Some((kind, size)) = object else {
                found.push(TextAt::Absent);
                continue;
            };
            let mut content = vec![0; size + 1];
            output.read_exact(&mut content)?;
            content.pop(); // the line end after the content
            found.push(if kind != "blob" {
                TextAt::Absent
            } else {
                match String::from_utf8(content) {
                    Ok(text) => TextAt::Text(text),
                    Err(_) => TextAt::NotText,
                }
            });
        }
        Ok(())
    })();
    drop(output);
    let written = writer.join();
    let status = child.wait().context("waiting for git cat-file")?;
    let stderr = said.join().unwrap_or_default();
    read.with_context(|| format!("reading files at {} from git", report::short_revision(base)))?;
    if !matches!(written, Ok(Ok(()))) || !status.success() {
        bail!(
            "git could not read files at {}: {}",
            report::short_revision(base),
            String::from_utf8_lossy(&stderr).trim()
        );
    }
    Ok(found)
}

/// What changed in the Rust files of a repository since `base`, as `git diff -U0` says
/// it. `within` is where the repository is in the workspace, for a submodule; the
/// workspace's own repository names the files from the workspace root (`--relative`),
/// even when the workspace is a directory of a larger repository.
fn rust_diff(dir: &Path, base: &str, within: Option<&str>) -> Result<String> {
    // `--text` and `--no-textconv` scoped to `*.rs`: a `.gitattributes` `-diff` or a
    // custom diff driver cannot hide changed Rust lines, and no large binary asset is
    // read into memory. The prefixes are given, whatever `diff.noprefix` says.
    let (source, destination) = match within {
        Some(within) => (
            format!("--src-prefix=a/{within}/"),
            format!("--dst-prefix=b/{within}/"),
        ),
        None => ("--src-prefix=a/".to_string(), "--dst-prefix=b/".to_string()),
    };
    let mut args = vec!["diff"];
    args.extend(git_index::PINNED_DIFF);
    args.extend(["-U0", "--inter-hunk-context=0", "--text"]);
    if within.is_none() {
        args.push("--relative");
    }
    args.extend([
        &source,
        &destination,
        "--end-of-options",
        base,
        "--",
        "*.rs",
    ]);
    git_output(dir, &args)
}

/// The files of the repository at `top` that differ from `base` (added, modified,
/// deleted: a rename is a deletion and an addition) and those git does not track or
/// ignore, each with `prefix` before its name.
fn changed_names(
    top: &Path,
    base: &str,
    prefix: &str,
    statuses: &mut BTreeMap<String, char>,
    untracked: &mut BTreeSet<String>,
) -> Result<()> {
    let mut args = vec!["diff"];
    args.extend(git_index::PINNED_DIFF);
    args.extend(["--name-status", "-z", "--end-of-options", base, "--"]);
    let listed = git_output(top, &args)?;
    let mut fields = listed.split('\0').filter(|field| !field.is_empty());
    while let Some(status) = fields.next() {
        let code = status.chars().next().unwrap_or('M');
        if let Some(path) = fields.next() {
            statuses.insert(format!("{prefix}{}", path.with_separators()), code);
        }
    }
    let others = git_output(top, &["ls-files", "-z", "--others", "--exclude-standard"])?;
    untracked.extend(
        others
            .split('\0')
            .filter(|name| !name.is_empty())
            .map(|name| format!("{prefix}{}", name.with_separators())),
    );
    Ok(())
}

/// The submodules the index of the repository at `top` has, by their paths in it.
fn submodule_paths(top: &Path) -> Result<Vec<String>> {
    let staged = git_output(top, &["ls-files", "-z", "--stage"])?;
    Ok(staged
        .split('\0')
        .filter_map(|entry| entry.split_once('\t'))
        .filter(|(meta, _)| meta.starts_with("160000 "))
        .map(|(_, path)| path.to_string())
        .collect())
}

/// A submodule whose changes were read: where it is, and the commit the comparison is
/// with (`None` when the outer repository had no such submodule then).
struct ReadSubmodule {
    git_rel: String,
    dir: PathBuf,
    base: Option<String>,
}

/// Everything `--since REV` says about one run of one package, taken once when the run
/// starts (formal/tla/SinceDiff.tla): the object REV named then, and what the files of
/// the user's tree differ from it in at that moment, just before they are copied.
/// Nothing is asked of git about REV again by name, and the diff is not taken again:
/// a commit or an edit while the run goes on changes neither.
///
/// The hunks are of the user's files as they were when the diff was taken. The copy is
/// made a moment later, so a text is checked to be the one its hunks are of
/// (`scope::fits`) before they are used on it.
pub(super) struct SinceChanges {
    /// The commit (or tree) REV named when the run started.
    pub(super) base: String,
    workspace: PathBuf,
    pub(super) git_top: PathBuf,
    /// The hunks of the Rust files of the workspace, and of the submodules in it.
    pub(super) hunks: Vec<scope::Hunk>,
    /// `A`, `M` or `D` (or `T`) by path from `git_top`, submodule files included.
    pub(super) statuses: BTreeMap<String, char>,
    /// Paths from `git_top` that git neither tracks nor ignores.
    pub(super) untracked: BTreeSet<String>,
    /// The texts of the untracked Rust files when the changes were taken, by path from
    /// `git_top` (`None` for one that was not UTF-8 text).
    untracked_texts: BTreeMap<String, Option<String>>,
    submodules: Vec<ReadSubmodule>,
    /// Submodules whose changes could not be read, by path from `git_top`, with why.
    pub(super) unread_submodules: Vec<(String, String)>,
}

impl SinceChanges {
    pub(super) fn take(workspace: &Path, revision: &str) -> Result<Self> {
        let workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        let base = pinned_since(&workspace, revision)?;
        let top = git_output(&workspace, &["rev-parse", "--show-toplevel"])?;
        let git_top = PathBuf::from(top.trim_end_matches(['\r', '\n']));
        let git_top = git_top.canonicalize().unwrap_or(git_top);
        let mut diff = rust_diff(&workspace, &base, None)?;
        let mut changes = Self {
            base: base.clone(),
            workspace,
            git_top: git_top.clone(),
            hunks: vec![],
            statuses: BTreeMap::new(),
            untracked: BTreeSet::new(),
            untracked_texts: BTreeMap::new(),
            submodules: vec![],
            unread_submodules: vec![],
        };
        changed_names(
            &git_top,
            &base,
            "",
            &mut changes.statuses,
            &mut changes.untracked,
        )?;
        changes.read_submodules(&git_top, Some(&base), "", &mut diff)?;
        changes.hunks = scope::hunks(&diff);
        // An untracked file is all new: what is new is the text it has now. Only regular
        // files of the workspace are read: a pipe (or a link to one) would wait for a
        // writer, and another project of the repository is not this run's.
        changes.untracked_texts = changes
            .untracked
            .iter()
            .filter(|git_rel| git_rel.ends_with(".rs"))
            .filter(|git_rel| changes.in_workspace(git_rel).is_some())
            .filter_map(|git_rel| {
                let path = git_top.join(git_rel);
                if !fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
                    return None;
                }
                let bytes = fs::read(path).ok()?;
                Some((git_rel.clone(), String::from_utf8(bytes).ok()))
            })
            .collect();
        Ok(changes)
    }

    /// The outer repository shows a submodule as one entry (`M vendor/dep`), whatever
    /// changed in it. The files of a submodule are copied and analysed like any others,
    /// so their changes are read where they are: in the submodule, against the commit
    /// the outer repository recorded for it at `base`.
    fn read_submodules(
        &mut self,
        top: &Path,
        base: Option<&str>,
        prefix: &str,
        diff: &mut String,
    ) -> Result<()> {
        for path in submodule_paths(top)? {
            let dir = top.join(&path);
            if !dir.join(".git").exists() {
                continue; // not checked out: there are no files of it to analyse
            }
            let git_rel = format!("{prefix}{path}");
            let recorded = match base {
                Some(base) => tree_entry(top, base, &path)?
                    .filter(|(kind, _)| kind == "commit")
                    .map(|(_, commit)| commit),
                None => None,
            };
            match self.read_submodule(&dir, recorded, &git_rel, diff) {
                // What changed is what changed in it, by its files: the moved commit of
                // the submodule as a whole says nothing more (and a test-only change in
                // it is not taken for a change of everything else).
                Ok(()) => {
                    self.statuses.remove(&git_rel);
                }
                // The submodule itself is the change that could not be looked into.
                Err(why) => self.unread_submodules.push((git_rel, format!("{why:#}"))),
            }
        }
        Ok(())
    }

    fn read_submodule(
        &mut self,
        dir: &Path,
        recorded: Option<String>,
        git_rel: &str,
        diff: &mut String,
    ) -> Result<()> {
        let base = match &recorded {
            Some(commit) => {
                git_output(
                    dir,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        "--end-of-options",
                        &format!("{commit}^{{commit}}"),
                    ],
                )
                .map_err(|_| {
                    anyhow!(
                        "the submodule does not have commit {} that the revision records for it",
                        report::short_revision(commit)
                    )
                })?;
                commit.clone()
            }
            // New since the revision: every file of it is, as against no files at all.
            None => git_output(dir, &["hash-object", "-t", "tree", "--stdin"])?
                .trim()
                .to_string(),
        };
        let (mut statuses, mut untracked) = (BTreeMap::new(), BTreeSet::new());
        changed_names(
            dir,
            &base,
            &format!("{git_rel}/"),
            &mut statuses,
            &mut untracked,
        )?;
        let within = self
            .git_top
            .join(git_rel)
            .strip_prefix(&self.workspace)
            .ok()
            .map(|within| within.to_string_lossy().with_separators());
        if let Some(within) = within.filter(|within| !within.is_empty()) {
            diff.push_str(&rust_diff(dir, &base, Some(&within))?);
        }
        self.statuses.extend(statuses);
        self.untracked.extend(untracked);
        self.submodules.push(ReadSubmodule {
            git_rel: git_rel.to_string(),
            dir: dir.to_path_buf(),
            base: recorded.clone(),
        });
        self.read_submodules(dir, recorded.as_deref(), &format!("{git_rel}/"), diff)
    }

    /// The changes since `revision`, taken once for the whole process (like the revision
    /// itself, `pinned_since`): every package of a workspace run, the preview of the
    /// shards and their runs, all have the same ones, however the files change meanwhile.
    pub(super) fn pinned(workspace: &Path, revision: &str) -> Result<std::sync::Arc<Self>> {
        use std::sync::{Arc, Mutex, OnceLock};
        type Taken = BTreeMap<(PathBuf, String), Arc<SinceChanges>>;
        static TAKEN: OnceLock<Mutex<Taken>> = OnceLock::new();
        let workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        let key = (workspace.clone(), revision.to_string());
        let mut taken = TAKEN
            .get_or_init(Default::default)
            .lock()
            .expect("no panic while held");
        if let Some(found) = taken.get(&key) {
            return Ok(Arc::clone(found));
        }
        let changes = Arc::new(Self::take(&workspace, revision)?);
        taken.insert(key, Arc::clone(&changes));
        Ok(changes)
    }

    /// The files among `files` (paths from the workspace root) whose text in the copy
    /// (`text_of`) is not the text the changes were taken of: edited, replaced, deleted,
    /// brought back or created after the changes were taken and before the copy was made
    /// (formal/tla/SinceDiff.tla). Their hunks undone there would put old lines where they
    /// never were, and their lines are not the changed ones: neither is used.
    ///
    /// - A file git tracks is the text that was diffed when undoing its hunks in it gives
    ///   its text at the revision (`scope::is_diffed_text`): for a file with no hunks, when
    ///   it is the text at the revision.
    /// - A file git did not track is the text it had when the changes were taken.
    /// - A file that is neither at the revision nor among the changes is new since: unless
    ///   git ignores it, it is one.
    /// - A symbolic link is not asked about: the file it leads to is.
    /// - A file that is not UTF-8 text is one only when it changed and `compiled` says
    ///   the package compiles it (otherwise it is no source of the program, such as a
    ///   fixture of the tests).
    pub(super) fn misfits(
        &self,
        files: impl IntoIterator<Item = String>,
        mut text_of: impl FnMut(&str) -> Result<Copied>,
        compiled: &dyn Fn(&str) -> bool,
    ) -> Result<BTreeSet<String>> {
        let untracked: BTreeSet<String> = self.untracked_in_workspace().into_iter().collect();
        let plain = |text: &str| text.replace("\r\n", "\n");
        let mut misfits = BTreeSet::new();
        let mut asked = vec![];
        // A file reached through a link (to a file, or under a linked directory) is
        // checked where it is: that is the path git and the changes know it by. One that
        // leads out of the workspace is not checked.
        let files: BTreeSet<String> = files
            .into_iter()
            .filter_map(|file| self.where_it_is(&file))
            .collect();
        for file in files {
            let Some(git_rel) = self.git_rel(&file) else {
                continue;
            };
            let status = self.statuses.get(&git_rel).copied();
            let changed = status.is_some()
                || untracked.contains(&file)
                || self.hunks.iter().any(|hunk| hunk.file == file);
            let copied = match text_of(&file)? {
                Copied::Missing => continue,
                Copied::NotText => {
                    if changed && compiled(&file) {
                        misfits.insert(file);
                    }
                    continue;
                }
                Copied::Text(text) => text,
            };
            if untracked.contains(&file) {
                let pinned = self.untracked_texts.get(&git_rel).cloned().flatten();
                if pinned.is_none_or(|pinned| plain(&pinned) != plain(&copied)) {
                    misfits.insert(file);
                }
                continue;
            }
            match status {
                Some('D') => {
                    misfits.insert(file);
                }
                status => asked.push((file, git_rel, status, copied)),
            }
        }
        let olds = self.texts_at_revision(asked.iter().map(|(_, git_rel, ..)| git_rel.as_str()))?;
        let mut unknown = vec![];
        for ((file, git_rel, status, copied), old) in asked.into_iter().zip(olds) {
            let old = match old {
                TextAt::Text(text) => text,
                TextAt::Absent if status == Some('A') => String::new(),
                TextAt::Absent => {
                    unknown.push((file, git_rel));
                    continue;
                }
                TextAt::NotText => {
                    misfits.insert(file);
                    continue;
                }
            };
            let hunks: Vec<&scope::Hunk> =
                self.hunks.iter().filter(|hunk| hunk.file == file).collect();
            if !scope::is_diffed_text(&copied, &hunks, &old) {
                misfits.insert(file);
            }
        }
        // Neither at the revision nor among the changes: made since, or ignored by git.
        let ignored = self.ignored(unknown.iter().map(|(_, git_rel)| git_rel.as_str()))?;
        misfits.extend(
            unknown
                .into_iter()
                .filter(|(_, git_rel)| !ignored.contains(git_rel))
                .map(|(file, _)| file),
        );
        Ok(misfits)
    }

    /// The paths among `git_rels` that git ignores, each asked of the repository it is
    /// in. One in a submodule that was not read counts as ignored: nothing is known of it.
    fn ignored<'a>(&self, git_rels: impl Iterator<Item = &'a str>) -> Result<BTreeSet<String>> {
        let mut by_repository: BTreeMap<PathBuf, Vec<(String, &str)>> = BTreeMap::new();
        let mut found = BTreeSet::new();
        for git_rel in git_rels {
            let unread = self.unread_submodules.iter().any(|(sub, _)| {
                git_rel
                    .strip_prefix(sub.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            });
            if unread {
                found.insert(git_rel.to_string());
                continue;
            }
            let inner = self
                .submodules
                .iter()
                .filter_map(|submodule| {
                    let path = git_rel
                        .strip_prefix(&submodule.git_rel)?
                        .strip_prefix('/')?;
                    Some((submodule, path))
                })
                .max_by_key(|(submodule, _)| submodule.git_rel.len());
            let (top, path) = match inner {
                Some((submodule, path)) => (submodule.dir.clone(), path.to_string()),
                None => (self.git_top.clone(), git_rel.to_string()),
            };
            by_repository.entry(top).or_default().push((path, git_rel));
        }
        for (top, paths) in by_repository {
            let ignored = ignored_by(&top, paths.iter().map(|(path, _)| path.as_str()))?;
            found.extend(
                paths
                    .into_iter()
                    .filter(|(path, _)| ignored.contains(path))
                    .map(|(_, git_rel)| git_rel.to_string()),
            );
        }
        Ok(found)
    }

    /// `text_at_revision` for many files, with one git call for those of the repository
    /// of the workspace.
    fn texts_at_revision<'a>(
        &self,
        git_rels: impl Iterator<Item = &'a str>,
    ) -> Result<Vec<TextAt>> {
        let git_rels: Vec<&str> = git_rels.collect();
        let in_submodule = |git_rel: &str| {
            self.submodules.iter().any(|submodule| {
                git_rel
                    .strip_prefix(&submodule.git_rel)
                    .is_some_and(|rest| rest.starts_with('/'))
            })
        };
        let outer: Vec<&str> = git_rels
            .iter()
            .copied()
            .filter(|git_rel| !in_submodule(git_rel))
            .collect();
        let mut outer_texts = texts_at(&self.git_top, &self.base, &outer)?.into_iter();
        git_rels
            .iter()
            .map(|git_rel| {
                if in_submodule(git_rel) {
                    Ok(match self.text_at_revision(git_rel)? {
                        Some(text) => TextAt::Text(text),
                        None => TextAt::Absent,
                    })
                } else {
                    Ok(outer_texts.next().expect("one text for each path asked"))
                }
            })
            .collect()
    }

    /// The lines that changed, of the files that are the text the diff was taken of (not
    /// one of `misfits`): those of the hunks, and all of a file git does not track.
    pub(super) fn scope(&self, misfits: &BTreeSet<String>) -> Scope {
        let hunks: Vec<scope::Hunk> = self
            .hunks
            .iter()
            .filter(|hunk| !misfits.contains(&hunk.file))
            .cloned()
            .collect();
        let mut scope = Scope::from_hunks(&hunks);
        for file in self.untracked_in_workspace() {
            if !misfits.contains(&file) {
                scope.add_whole_file(&file);
            }
        }
        scope
    }

    /// The Rust files of the package in its copy (`package_dir`), and of no crate of its
    /// own inside it, as paths from the root of the copy (`copy`).
    pub(super) fn package_rust_files(copy: &Path, package_dir: &Path) -> Vec<String> {
        let mut found = vec![];
        let mut pending = vec![package_dir.to_path_buf()];
        while let Some(dir) = pending.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    if !path.join("Cargo.toml").is_file() {
                        pending.push(path);
                    }
                } else if kind.is_file()
                    && path.extension().is_some_and(|ext| ext == "rs")
                    && let Ok(relative) = path.strip_prefix(copy)
                {
                    found.push(relative.to_string_lossy().with_separators());
                }
            }
        }
        found
    }

    /// A path from the workspace root as a path from `git_top`.
    fn git_rel(&self, file: &str) -> Option<String> {
        let full = self.workspace.join(file);
        let git_rel = full.strip_prefix(&self.git_top).ok()?;
        Some(git_rel.to_string_lossy().with_separators())
    }

    /// The path from the workspace root of the file `file` is, through any links on the
    /// way; `None` if that is out of the workspace or it cannot be told. A file that is not
    /// there is where its name says.
    fn where_it_is(&self, file: &str) -> Option<String> {
        let named = self.workspace.join(file);
        let Ok(real) = named.canonicalize() else {
            return Some(file.to_string());
        };
        if real == named {
            return Some(file.to_string());
        }
        let within = real.strip_prefix(&self.workspace).ok()?;
        Some(within.to_string_lossy().with_separators())
    }

    /// A path from `git_top` as a path from the workspace root, if it is in the workspace.
    fn in_workspace(&self, git_rel: &str) -> Option<String> {
        let within = self.git_top.join(git_rel);
        let within = within.strip_prefix(&self.workspace).ok()?;
        Some(within.to_string_lossy().with_separators())
    }

    /// The files of the workspace that git neither tracks nor ignores, from its root.
    pub(super) fn untracked_in_workspace(&self) -> Vec<String> {
        self.untracked
            .iter()
            .filter_map(|file| self.in_workspace(file))
            .collect()
    }

    /// The files of the workspace that were modified, added, deleted or are untracked,
    /// from its root.
    pub(super) fn changed_files(&self) -> Vec<String> {
        let files: BTreeSet<String> = self
            .statuses
            .keys()
            .chain(&self.untracked)
            .filter_map(|file| self.in_workspace(file))
            .collect();
        files.into_iter().collect()
    }

    /// The UTF-8 text a file (by its path from `git_top`) had at the revision: `Ok(None)`
    /// if it was not there or was not UTF-8 text.
    pub(super) fn text_at_revision(&self, git_rel: &str) -> Result<Option<String>> {
        let inner = self
            .submodules
            .iter()
            .filter_map(|submodule| {
                let path = git_rel
                    .strip_prefix(&submodule.git_rel)?
                    .strip_prefix('/')?;
                Some((submodule, path))
            })
            .max_by_key(|(submodule, _)| submodule.git_rel.len());
        match inner {
            Some((submodule, path)) => match &submodule.base {
                Some(base) => text_at(&submodule.dir, base, path),
                None => Ok(None),
            },
            None => text_at(&self.git_top, &self.base, git_rel),
        }
    }
}

/// A change since the revision that the run says nothing about, and why: named in the
/// report and counted as not evaluated, so that a run with one is not a clean run.
pub(super) struct UnevaluatedChange {
    /// The file, or the directory of a submodule, from the workspace root.
    pub(super) path: String,
    pub(super) why: String,
}

/// The changed Rust files of the selected package that no analysis accounts for: not a
/// file of the modules that are analysed (`analysed`), and not one that some other target
/// of the workspace is known to compile (`known`: the tests, the examples, a build
/// script, a module marked not to be mutated; never a file that the production code of
/// the package leads to, which is analysed or is named here). Such a file may well be part of the program, by a
/// module declaration that cannot be followed (one a macro expands to): saying nothing
/// of it would be saying that nothing changed.
///
/// Also the submodules of the package whose changes could not be read.
///
/// A file under another manifest (a crate of its own inside the package directory) is
/// that crate's, and a file the user excluded is not asked about.
///
/// `members` are the directories of the other packages of the workspace, as the user has
/// them. `reached` are the files of the user's tree that the package's targets lead to: a
/// submodule that one of them is in is the package's, wherever it is. With
/// `unresolved_include` (the analysed code has an `include!` that cannot be followed and
/// may be of any source file), every changed Rust file that is not analysed is named,
/// whoever else compiles it: how a test reaches a file says nothing of what the library
/// includes.
#[allow(clippy::too_many_arguments)]
pub(super) fn unattributed_changes(
    since: &SinceChanges,
    package_orig_dir: &Path,
    members: &[PathBuf],
    reached: &[PathBuf],
    unresolved_include: bool,
    excluded: &dyn Fn(&Path) -> bool,
    analysed: &dyn Fn(&Path) -> bool,
    known: &mut dyn FnMut(&Path) -> Result<bool>,
) -> Result<Vec<UnevaluatedChange>> {
    let package_dir = package_orig_dir
        .canonicalize()
        .unwrap_or_else(|_| package_orig_dir.to_path_buf());
    let mut found = vec![];
    for (git_rel, why) in &since.unread_submodules {
        let dir = since.git_top.join(git_rel);
        let of_package = dir.starts_with(&package_dir)
            || package_dir.starts_with(&dir)
            || reached.iter().any(|file| file.starts_with(&dir));
        if of_package && let Some(path) = since.in_workspace(git_rel) {
            found.push(UnevaluatedChange {
                path,
                why: format!(
                    "a git submodule whose changes since the revision could not be read ({why})"
                ),
            });
        }
    }
    let changed: BTreeSet<String> = since
        .hunks
        .iter()
        .map(|hunk| hunk.file.clone())
        .chain(since.untracked_in_workspace())
        .filter(|file| file.ends_with(".rs"))
        .collect();
    let may_be_included = "changed since the revision; the code of the package includes a \
                           file named by an expression that cannot be followed (such as a \
                           variable a build script sets), which may be this one: it was not \
                           analysed";
    // The files the package compiles through a link, by another path than git knows them
    // by: their changes are not in the scope of the path they are analysed at.
    let linked: BTreeSet<PathBuf> = reached
        .iter()
        .filter(|file| file.starts_with(&since.workspace))
        .filter_map(|file| {
            let real = file.canonicalize().ok()?;
            (real != *file).then_some(real)
        })
        .collect();
    // The member whose directory a path is in, the deepest: `None` if no member's.
    let owner = |full: &Path| -> Option<&Path> {
        members
            .iter()
            .map(PathBuf::as_path)
            .chain(std::iter::once(package_dir.as_path()))
            .filter(|dir| full.starts_with(dir))
            .max_by_key(|dir| dir.components().count())
    };
    let of_package = |full: &Path| owner(full).is_none_or(|dir| dir == package_dir);
    // A link git tracks that changed (retargeted, made, or made a link): what it leads to
    // now was not compared with anything, whatever it is named.
    for (git_rel, status) in &since.statuses {
        let Some(file) = since.in_workspace(git_rel) else {
            continue;
        };
        let full = since.workspace.join(&file);
        let is_link = fs::symlink_metadata(&full).is_ok_and(|meta| meta.is_symlink());
        if *status == 'D' || !(is_link || *status == 'T') || excluded(&full) {
            continue;
        }
        let used = reached.iter().any(|reached| reached.starts_with(&full));
        if (full.starts_with(&package_dir) && of_package(&full)) || used {
            found.push(UnevaluatedChange {
                path: file,
                why: "a symbolic link changed since the revision: what it leads to was not \
                      compared"
                    .to_string(),
            });
        }
    }
    for file in changed {
        let full = since.workspace.join(&file);
        if excluded(&full) || analysed(&full) {
            continue;
        }
        if !full.is_file() {
            // There when the changes were read, gone from the copy: deleted since. What it
            // was is not analysed. It is the package's unless it is in the directory of
            // another member, which names it.
            let deleted_then = since
                .git_rel(&file)
                .is_some_and(|git_rel| since.statuses.get(&git_rel) == Some(&'D'));
            if !deleted_then && of_package(&full) {
                found.push(UnevaluatedChange {
                    path: file,
                    why: "changed since the revision, and deleted after the run read those \
                          changes: it was not analysed; run again"
                        .to_string(),
                });
            }
            continue;
        }
        if linked.contains(&full) {
            found.push(UnevaluatedChange {
                path: file,
                why: "changed since the revision; the package compiles this file through a \
                      symbolic link, by another path: it was not analysed"
                    .to_string(),
            });
            continue;
        }
        if unresolved_include {
            found.push(UnevaluatedChange {
                path: file,
                why: may_be_included.to_string(),
            });
            continue;
        }
        if !full.starts_with(&package_dir) {
            continue;
        }
        let of_another_crate = full
            .ancestors()
            .skip(1)
            .take_while(|dir| *dir != package_dir)
            .any(|dir| dir.join("Cargo.toml").is_file());
        if of_another_crate || known(&full)? {
            continue;
        }
        found.push(UnevaluatedChange {
            path: file,
            why: "changed since the revision, but no module declaration or include that \
                  can be followed leads to this file: it was not analysed"
                .to_string(),
        });
    }
    Ok(found)
}

/// Whether any production input, build/manifest/data file, external workspace file, or
/// non-test deleted/renamed file changed since the revision (`SinceChanges::statuses` and
/// `SinceChanges::untracked`, as taken when the run started).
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
    untracked: &std::collections::BTreeSet<String>,
    pure_test_only_copy_files: &HashSet<PathBuf>,
    curr_test_only_copy_files: &HashSet<PathBuf>,
    rev_test_only_copy_files: &HashSet<PathBuf>,
) -> Result<bool> {
    let is_ignored_dir = |full: &Path| ignore_dirs.iter().any(|dir| full.starts_with(dir));

    for rel in untracked {
        let full = git_top.join(rel);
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

#[cfg(test)]
pub(super) fn blame_error(
    error: &CompileError,
    files: &[SourceFile],
    copy: &Path,
    disabled: &HashSet<u32>,
) -> Vec<u32> {
    blame_with_exact(error, files, copy, disabled, &mut HashSet::new())
}

pub(super) fn unviable_body(site: &Site, exact: &HashSet<u32>) -> bool {
    matches!(site.kind, SiteKind::Body { .. }) && exact.contains(&site.id)
}

/// The sites to disable for one compile error, from the most to the least specific guess:
/// the innermost site at a primary span, at a secondary span, any site on the line of a
/// primary span, and finally every site of the file.
pub(super) fn blame_with_exact(
    error: &CompileError,
    files: &[SourceFile],
    copy: &Path,
    disabled: &HashSet<u32>,
    exact: &mut HashSet<u32>,
) -> Vec<u32> {
    if is_non_probe_error(error, files, copy) {
        return vec![];
    }
    let enabled = |id: u32| !disabled.contains(&id);
    let file_of = |span: &ErrorSpan| {
        let path = copy.join(&span.file);
        files.iter().find(|f| f.path == path)
    };
    let mut innermost = |spans: &[ErrorSpan], primary: bool| -> Vec<u32> {
        let mut ids = vec![];
        for span in spans {
            if let Some(file) = file_of(span) {
                let rendered = file.rendered.as_ref().expect("rendered before building");
                // Inside the text of a probe, that probe is the one that does not fit.
                match rendered
                    .inserted_by(span.byte_start)
                    .filter(|id| enabled(*id))
                {
                    Some(id) => {
                        if primary {
                            exact.insert(id);
                        }
                        ids.push(id);
                    }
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
    [(&error.primary, true), (&error.secondary, false)]
        .into_iter()
        .map(|(spans, primary)| innermost(spans, primary))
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

#[cfg(test)]
mod since_tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = git_index::user_repository(dir).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    /// A repository with `src/lib.rs` committed, and the branch `base` at that commit.
    fn repository(name: &str) -> (PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("tmt-since-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        let dir = dir.canonicalize().unwrap();
        git(&dir, &["init", "-q"]);
        git(&dir, &["config", "user.name", "Test"]);
        git(&dir, &["config", "user.email", "test@example.com"]);
        fs::write(dir.join("src/lib.rs"), "one\ntwo\nthree\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "base"]);
        git(&dir, &["branch", "base"]);
        let commit = git(&dir, &["rev-parse", "HEAD"]);
        (dir, commit)
    }

    #[test]
    fn the_revision_is_the_commit_it_named_at_the_start_wherever_the_name_goes_later() {
        let (dir, first) = repository("pinned");
        assert_eq!(pinned_since(&dir, "base").unwrap(), first);
        fs::write(dir.join("src/lib.rs"), "one\nTWO\nthree\n").unwrap();
        let before = SinceChanges::take(&dir, "base").unwrap();
        assert_eq!(before.base, first);
        assert_eq!(before.hunks.len(), 1);
        assert_eq!(before.hunks[0].old, "two\n");
        assert_eq!(before.hunks[0].new, "TWO\n");

        // The user commits the change and moves the branch the revision was given as.
        git(&dir, &["commit", "-q", "-a", "-m", "second"]);
        git(&dir, &["branch", "-f", "base", "HEAD"]);
        let second = git(&dir, &["rev-parse", "HEAD"]);
        assert_ne!(second, first);
        // The name now means another commit, against which nothing changed.
        assert_eq!(resolve_since(&dir, "base").unwrap(), second);
        // The run goes on with the commit it started with: the same change, the same text
        // of the file as it was.
        assert_eq!(pinned_since(&dir, "base").unwrap(), first);
        let after = SinceChanges::take(&dir, "base").unwrap();
        assert_eq!(after.base, first);
        assert_eq!(after.hunks, before.hunks);
        assert_eq!(
            after.text_at_revision("src/lib.rs").unwrap().as_deref(),
            Some("one\ntwo\nthree\n")
        );
        assert_eq!(after.changed_files(), ["src/lib.rs"]);

        // The hunks are of the text they were taken from, and of no later one.
        assert!(scope::fits("one\nTWO\nthree\n", &before.hunks));
        assert!(!scope::fits("zero\none\nTWO\nthree\n", &before.hunks));
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_file_reached_through_a_link_is_checked_where_it_is() {
        let (top, _) = repository("links");
        // The workspace is a directory of the repository, beside another project.
        let dir = top.join("ws");
        fs::create_dir_all(dir.join("src/real")).unwrap();
        fs::create_dir_all(top.join("sibling")).unwrap();
        fs::write(dir.join("src/real/leaf.rs"), "leaf\n").unwrap();
        fs::write(dir.join("src/target.rs"), "target\n").unwrap();
        std::os::unix::fs::symlink("real", dir.join("src/alias")).unwrap();
        std::os::unix::fs::symlink("target.rs", dir.join("src/link.rs")).unwrap();
        git(&top, &["add", "-A"]);
        git(&top, &["commit", "-q", "-m", "links"]);
        // Untracked at the diff: a link to a pipe, and a file of the other project.
        let pipe = dir.join("pipe");
        let made = Command::new("mkfifo").arg(&pipe).status().unwrap();
        assert!(made.success());
        std::os::unix::fs::symlink("../pipe", dir.join("src/pipe.rs")).unwrap();
        fs::write(top.join("sibling/other.rs"), "other\n").unwrap();
        // Reading the pipe would wait for a writer that never comes.
        let (sender, receiver) = std::sync::mpsc::channel();
        let workspace = dir.clone();
        std::thread::spawn(move || {
            let _ = sender.send(SinceChanges::take(&workspace, "HEAD"));
        });
        let taken = receiver
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the changes are taken without reading a pipe")
            .unwrap();
        assert!(
            taken
                .untracked_texts
                .keys()
                .all(|file| file.starts_with("ws/")),
            "{:?}",
            taken.untracked_texts.keys()
        );
        assert!(!taken.untracked_texts.contains_key("ws/src/pipe.rs"));
        let files = || ["src/alias/leaf.rs", "src/link.rs"].map(str::to_string);
        let copy_of = |edits: &'static [(&'static str, &'static str)]| {
            let dir = dir.clone();
            move |file: &str| -> Result<Copied> {
                Ok(match edits.iter().find(|(name, _)| *name == file) {
                    Some((_, text)) => Copied::Text(text.to_string()),
                    None => {
                        fs::read_to_string(dir.join(file)).map_or(Copied::Missing, Copied::Text)
                    }
                })
            }
        };
        // A tree as it was committed: nothing to name, and git is not asked about a path
        // under a link (it refuses to answer).
        assert!(
            taken
                .misfits(files(), copy_of(&[]), &|_| true)
                .unwrap()
                .is_empty()
        );
        // What a link leads to, edited after the diff, is named where it is.
        assert_eq!(
            taken
                .misfits(
                    files(),
                    copy_of(&[("src/real/leaf.rs", "edited\n")]),
                    &|_| true
                )
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            ["src/real/leaf.rs"]
        );
        assert_eq!(
            taken
                .misfits(files(), copy_of(&[("src/target.rs", "edited\n")]), &|_| {
                    true
                })
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            ["src/target.rs"]
        );
        let _ = fs::remove_file(&pipe);
        fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn a_copy_is_the_text_the_diff_was_taken_of_or_its_files_are_named() {
        let (dir, _) = repository("misfit");
        let base_other = "a\nb\nc\n";
        fs::write(dir.join("src/other.rs"), base_other).unwrap();
        fs::write(dir.join("src/gone.rs"), "gone\n").unwrap();
        fs::write(
            dir.join("src/guard.rs"),
            "fn f() {\n    guard;\n    n > 3\n}\n",
        )
        .unwrap();
        // A link to another file, a fixture that is not UTF-8, and a file git ignores.
        #[cfg(unix)]
        std::os::unix::fs::symlink("other.rs", dir.join("src/alias.rs")).unwrap();
        fs::write(dir.join("src/bytes.rs"), b"\xff\xfe\n").unwrap();
        fs::write(dir.join(".gitignore"), "src/ignored.rs\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "other"]);
        // At the diff: one line changed, one guard removed (a hunk with no new lines), a
        // file deleted, a new file git does not track; `other.rs` as it was.
        fs::write(dir.join("src/lib.rs"), "one\nTWO\nthree\n").unwrap();
        fs::write(dir.join("src/guard.rs"), "fn f() {\n    n > 3\n}\n").unwrap();
        fs::remove_file(dir.join("src/gone.rs")).unwrap();
        fs::write(dir.join("src/new.rs"), "new\n").unwrap();
        fs::write(dir.join("src/added.rs"), "added\n").unwrap();
        git(&dir, &["add", "src/added.rs"]);
        let taken = SinceChanges::take(&dir, "HEAD").unwrap();
        let files = || {
            [
                "lib", "other", "guard", "gone", "new", "added", "ignored", "absent", "alias",
                "bytes", "created",
            ]
            .map(|name| format!("src/{name}.rs"))
        };
        let copy_of = |edits: &[(&str, Option<&str>)]| {
            let edits: BTreeMap<String, Option<String>> = edits
                .iter()
                .map(|(file, text)| (file.to_string(), text.map(str::to_string)))
                .collect();
            let dir = dir.clone();
            move |file: &str| -> Result<Copied> {
                let text = match edits.get(file) {
                    Some(text) => text.clone(),
                    None => match fs::read(dir.join(file)) {
                        Ok(bytes) => match String::from_utf8(bytes) {
                            Ok(text) => Some(text),
                            Err(_) => return Ok(Copied::NotText),
                        },
                        Err(_) => None,
                    },
                };
                Ok(text.map_or(Copied::Missing, Copied::Text))
            }
        };
        let misfits = |edits: &[(&str, Option<&str>)]| {
            taken
                .misfits(files(), copy_of(edits), &|_| true)
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>()
        };
        // Copied as diffed; a file git ignores is not asked about.
        assert!(misfits(&[("src/ignored.rs", Some("anything\n"))]).is_empty());
        // A line put above the removed guard, or a line of a changed file moved.
        assert_eq!(
            misfits(&[("src/guard.rs", Some("// edited\nfn f() {\n    n > 3\n}\n"))]),
            ["src/guard.rs"]
        );
        assert_eq!(
            misfits(&[("src/lib.rs", Some("zero\none\nTWO\nthree\n"))]),
            ["src/lib.rs"]
        );
        // A file that had not changed at the diff, edited before the copy.
        assert_eq!(
            misfits(&[("src/other.rs", Some("a\nB\nc\n"))]),
            ["src/other.rs"]
        );
        // A deleted file back in the copy; a file git did not track, with other text than
        // it had then; a file made since.
        assert_eq!(misfits(&[("src/gone.rs", Some("gone\n"))]), ["src/gone.rs"]);
        assert_eq!(misfits(&[("src/new.rs", Some("newer\n"))]), ["src/new.rs"]);
        assert_eq!(
            misfits(&[("src/created.rs", Some("created\n"))]),
            ["src/created.rs"]
        );
        // A file added to the index is new in the lines the diff has of it.
        assert_eq!(
            misfits(&[("src/added.rs", Some("added again\n"))]),
            ["src/added.rs"]
        );
        // A file git ignores does not keep the others from being asked about.
        assert_eq!(
            misfits(&[
                ("src/ignored.rs", Some("anything\n")),
                ("src/other.rs", Some("a\nB\nc\n")),
            ]),
            ["src/other.rs"]
        );
        // Edited and put back before the copy: the copy is the text that was diffed.
        assert!(misfits(&[("src/other.rs", Some(base_other))]).is_empty());
        // A file the copy does not have is not used.
        assert!(misfits(&[("src/lib.rs", None)]).is_empty());
        assert!(
            taken
                .misfits(files(), |_| bail!("unreadable"), &|_| true)
                .is_err()
        );
        // Text that is not UTF-8 is a change only of a file that changed and is compiled.
        let not_text = |file: &str| {
            Ok(if file == "src/bytes.rs" || file == "src/new.rs" {
                Copied::NotText
            } else {
                Copied::Missing
            })
        };
        assert!(taken.misfits(files(), not_text, &|_| true).unwrap().len() == 1);
        assert!(
            taken
                .misfits(files(), not_text, &|_| false)
                .unwrap()
                .is_empty()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_changes_are_taken_once_for_the_whole_process() {
        let (dir, _) = repository("once");
        fs::write(dir.join("src/lib.rs"), "one\nTWO\nthree\n").unwrap();
        let first = SinceChanges::pinned(&dir, "HEAD").unwrap();
        // Edited while an earlier package of the run goes on: the same changes for all.
        fs::write(dir.join("src/lib.rs"), "one\nTWO\nTHREE\n").unwrap();
        let again = SinceChanges::pinned(&dir, "HEAD").unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &again));
        assert_eq!(again.hunks.len(), 1);
        assert_eq!(again.hunks[0].new, "TWO\n");
        // Taken anew, the diff would differ.
        assert_ne!(SinceChanges::take(&dir, "HEAD").unwrap().hunks, first.hunks);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_submodule_whose_changes_were_read_is_known_by_its_files_alone() {
        let (dir, _) = repository("gitlink");
        let origin = dir.with_extension("origin");
        let _ = fs::remove_dir_all(&origin);
        fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q"]);
        git(&origin, &["config", "user.name", "Test"]);
        git(&origin, &["config", "user.email", "test@example.com"]);
        fs::write(origin.join("inner.rs"), "a\nb\n").unwrap();
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "-q", "-m", "inner"]);
        git(
            &dir,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                origin.to_str().unwrap(),
                "src/sub",
            ],
        );
        git(&dir, &["commit", "-q", "-m", "submodule"]);
        let sub = dir.join("src/sub");
        git(&sub, &["config", "user.name", "Test"]);
        git(&sub, &["config", "user.email", "test@example.com"]);
        fs::write(sub.join("inner.rs"), "a\nB\n").unwrap();
        git(&sub, &["commit", "-q", "-a", "-m", "change"]);

        // The outer repository sees the submodule's commit move. What changed is what
        // changed in it: the file, and not the submodule as a whole.
        let read = SinceChanges::take(&dir, "HEAD").unwrap();
        assert!(read.unread_submodules.is_empty());
        assert_eq!(
            read.statuses.keys().collect::<Vec<_>>(),
            ["src/sub/inner.rs"]
        );

        // When the submodule cannot be read inside, the submodule itself is the change.
        let orphan = git(&sub, &["commit-tree", "-m", "unrelated", "HEAD^{tree}"]);
        git(&sub, &["update-ref", "HEAD", &orphan]);
        git(&sub, &["remote", "remove", "origin"]);
        git(&sub, &["reflog", "expire", "--expire=now", "--all"]);
        git(&sub, &["gc", "-q", "--prune=now"]);
        let unread = SinceChanges::take(&dir, "HEAD").unwrap();
        assert_eq!(unread.unread_submodules.len(), 1);
        assert_eq!(unread.statuses.keys().collect::<Vec<_>>(), ["src/sub"]);
        fs::remove_dir_all(dir).unwrap();
        fs::remove_dir_all(origin).unwrap();
    }

    #[test]
    fn one_revision_is_a_commit_or_a_tree_and_nothing_else() {
        let (dir, commit) = repository("resolve");
        let tree = git(&dir, &["rev-parse", "HEAD^{tree}"]);
        git(&dir, &["tag", "-a", "-m", "tagged", "v1"]);
        assert_eq!(resolve_since(&dir, "HEAD").unwrap(), commit);
        assert_eq!(resolve_since(&dir, "v1").unwrap(), commit);
        assert_eq!(resolve_since(&dir, &commit[..12]).unwrap(), commit);
        assert_eq!(resolve_since(&dir, &tree).unwrap(), tree);
        for refused in [
            "HEAD..HEAD",
            "HEAD...",
            "^HEAD",
            "--output=out",
            "--all",
            "-n1",
            "-",
            "--help",
            "--upload-pack=touch out",
            "HEAD:src/lib.rs",
            "HEAD HEAD",
            "HEAD\nHEAD",
            "missing",
            "",
        ] {
            let message = format!("{:#}", resolve_since(&dir, refused).unwrap_err());
            assert!(
                message.contains("does not name one commit"),
                "{refused}: {message}"
            );
        }
        assert!(!dir.join("out").exists());
        // Outside of any repository there is no revision to name.
        let outside = std::env::temp_dir();
        if git_output(&outside, &["rev-parse", "--git-dir"]).is_err() {
            assert!(resolve_since(&outside, "HEAD").is_err());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn changes_start_at_the_merge_base_with_the_branch_that_is_named() {
        let (dir, base) = repository("merge-base");
        git(&dir, &["branch", "upstream"]);
        fs::write(dir.join("mine.txt"), "mine").unwrap();
        git(&dir, &["add", "mine.txt"]);
        git(&dir, &["commit", "-q", "-m", "mine"]);
        let mine = git(&dir, &["rev-parse", "HEAD"]);
        // What others did meanwhile, without touching the files here.
        let theirs = git(
            &dir,
            &["commit-tree", "-m", "theirs", "-p", &base, "HEAD^{tree}"],
        );
        git(&dir, &["update-ref", "refs/heads/upstream", &theirs]);
        for (revision, expected) in [
            ("upstream", &base),
            (theirs.as_str(), &base),
            ("HEAD", &mine),
            ("HEAD~1", &base),
        ] {
            assert_eq!(
                resolve_since(&dir, revision).unwrap(),
                *expected,
                "{revision}"
            );
        }
        // A history without a commit in common, as a shallow clone can have.
        let orphan = git(&dir, &["commit-tree", "-m", "orphan", "HEAD^{tree}"]);
        let message = format!("{:#}", resolve_since(&dir, &orphan).unwrap_err());
        assert!(
            message.contains("no merge base") && message.contains("fetch"),
            "{message}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_that_cannot_be_read_at_the_revision_is_not_taken_for_one_that_was_not_there() {
        let (dir, commit) = repository("text-at");
        assert_eq!(
            text_at(&dir, &commit, "src/lib.rs").unwrap().as_deref(),
            Some("one\ntwo\nthree\n")
        );
        // Not there, a directory, and a name with pathspec characters: no file.
        assert_eq!(text_at(&dir, &commit, "src/missing.rs").unwrap(), None);
        assert_eq!(text_at(&dir, &commit, "src").unwrap(), None);
        assert_eq!(text_at(&dir, &commit, "src/*.rs").unwrap(), None);
        assert_eq!(text_at(&dir, &commit, ":(glob)src/*.rs").unwrap(), None);

        // The tree says the file is there, and its content is gone from the repository.
        let blob = git(&dir, &["rev-parse", "HEAD:src/lib.rs"]);
        let object = dir.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
        fs::remove_file(&object).unwrap();
        let message = format!("{:#}", text_at(&dir, &commit, "src/lib.rs").unwrap_err());
        assert!(message.contains("could not read `src/lib.rs`"), "{message}");
        // And a revision that is not in the repository at all.
        assert!(text_at(&dir, &"0".repeat(40), "src/lib.rs").is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn only_inserted_body_text_proves_a_body_unviable() {
    let copy = Path::new("/work");
    let source = "pub fn f(n: u32) -> u32 { n + 2 }";
    let mut sites = instrument::discover(source, 0).unwrap().sites;
    sites.retain(|s| matches!(s.kind, SiteKind::Body { .. }));
    let id = sites[0].id;
    let rendered = instrument::render(source, &sites, &|_| true);
    let probe = (0..rendered.text.len())
        .find(|&i| rendered.inserted_by(i) == Some(id))
        .unwrap();
    let files = [SourceFile {
        display: "lib.rs".into(),
        path: copy.join("lib.rs"),
        owners: BTreeSet::new(),
        compiled_by: BTreeSet::new(),
        lines: scope::LineIndex::new(source),
        original: source.into(),
        places: vec![],
        sites,
        rebuild_sites: vec![],
        rendered: Some(rendered),
    }];
    for (byte_start, secondary, unviable) in [
        (0, false, false),
        (probe, false, true),
        (probe, true, false),
    ] {
        let mut error = CompileError {
            code: None,
            message: String::new(),
            primary: vec![ErrorSpan {
                file: "lib.rs".into(),
                byte_start,
                line: 1,
            }],
            secondary: vec![],
            notes: vec![],
            rendered: String::new(),
        };
        if secondary {
            error.secondary = std::mem::take(&mut error.primary);
        }
        let mut exact = HashSet::new();
        let ids = blame_with_exact(&error, &files, copy, &HashSet::new(), &mut exact);
        assert!(ids.contains(&id));
        assert_eq!(unviable_body(&files[0].sites[0], &exact), unviable);
    }
}
